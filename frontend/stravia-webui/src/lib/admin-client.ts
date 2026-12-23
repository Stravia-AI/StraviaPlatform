import { SvelteSet, SvelteMap } from 'svelte/reactivity'
import { isCommitted, refreshSnapshots } from '#lib/project-commit.js'
import type { QueryClient, QueryKey } from '@tanstack/svelte-query'
import {
  accountData,
  checkedCurrency,
  hasKeyBalances,
  checkedKeyPage,
  checkedOverview,
  checkedSeries,
  checkedModels,
  checkedProviders,
  checkedApiKeyStats,
  checkedRpm,
  checkedSpend,
  present,
  requireAccountResult,
} from '#lib/account-response.js'
import { observationData } from '#lib/observation-snapshot.js'
import { adminSdk, observationFetch } from '#lib/admin-sdk.js'
import {
  builtinSnapshot,
  customSnapshot,
  discoveryPage,
  reusePage,
  receipt,
  redactionData,
  ruleReceipt,
} from '#lib/redaction-snapshot.js'
import { readReport, reports } from '#lib/report-response.js'
import * as snapshot from './media-snapshot.js'
import {
  mediaGenerationGet,
  mediaGenerationUpdate,
  mediaGenerationEligibleRoutes,
  mediaUnderstandingGet,
  mediaUnderstandingUpdate,
  platformLlmGet,
  platformLlmUpdate,
  platformLlmConversationTitle,
  platformLlmProviderConfigGroup,
  connectClientsPreview,
  connectClientsOmpOptions,
  connectClientsPrompts,
} from '#lib/generated/admin/index.js'
import type { ClientInputWritable } from '#lib/generated/admin/types.gen.js'
import { accessSnapshot, searchSnapshot, routeSnapshot, projectWebSnapshot } from '#lib/web-snapshot.js'
import { sourceSnapshot, pluginSnapshot, marketSnapshot } from '#lib/plugin-snapshot.js'
import type { NodePolicy as WorkerPolicyInput } from '#lib/generated/admin/types.gen.js'
import {
  webProviderKindList,
  webProviderList,
  webProviderCreate,
  webProviderGet,
  webProviderUpdate,
  webProviderDelete,
  webProviderTest,
  webAccessGet,
  webAccessUpdate,
  webSearchGet,
  webSearchUpdate,
  webSearchExternalRoutes,
  statsOverview,
  statsRuntimeResources,
  statsSeries,
  statsModels,
  statsProviders,
  statsWorkers,
  statsApiKeys,
  statsProjects,
  systemCapabilities,
  systemStatus,
  redactionRules,
  redactionDisable,
  redactionTest,
  redactionCustomList,
  redactionCustomCreate,
  redactionCustomUpdate,
  redactionCustomDelete,
  redactionDiscoveryList,
  redactionDiscoveryHit,
  redactionDiscoveryReuses,
  currencyGet,
  currencySet,
  spendPreview,
  userQuotaRpmGet,
  userQuotaRpmUpdate,
  userQuotaSpendGet,
  userQuotaSpendUpdate,
  pluginMarketplaceGet,
  pluginMarketplacePreviewInstall,
  pluginMarketplaceRefresh,
  pluginSourceList,
  pluginSourceConfirm,
  pluginSourcePreview,
  pluginSourceDelete,
  pluginSourceUpdate,
  pluginSourceTrustConfirm,
  pluginSourceTrustPreview,
  pluginList,
  pluginConfirm,
  pluginImport,
  pluginUninstall,
  pluginRestore,
  providerList,
  providerCreate,
  providerModelList,
  providerModelCreate,
  providerModelSync,
  providerModelSyncState,
  providerModelUpdateSyncState,
  providerModelGet,
  providerModelUpdate,
  providerModelDelete,
  providerModelPrepare,
  providerModelSelect,
  providerModelRestoreSync,
  providerModelCapabilities,
  providerModelUnpause,
  providerModelUnpauseAll,
  providerAccountLinks,
  providerAccountResume,
  providerCostList,
  providerCostAppend,
  providerAllowanceList,
  providerAllowanceGet,
  providerAllowanceRefresh,
  providerAllowanceReset,
  providerAllowanceGuards,
  providerUpdate,
  providerDelete,
  providerPreview,
  providerPublishBindings,
  providerCreateOauth,
  providerCopy,
  providerCopyStatus,
  providerTest,
  providerTestModels,
  vendorList,
  catalogModels,
  modelChangeList,
  modelChangeGet,
  providerOauthStatus,
  providerOauthReconnect,
  providerOauthLogout,
  providerOauthBind,
  providerUpdateOauth,
  oauthInit,
  oauthRefreshToken,
  oauthStatus,
  oauthCancel,
  oauthComplete,
  oauthProxy,
  routeList,
  routeCreate,
  routeGet,
  routeTargetStatuses,
  routeBind,
  routeBindBatch,
  routeUnbind,
  routeUpdate,
  routeDelete,
  routeResetTargetThinking,
  routeRegenerateTargetThinking,
  routeResetGroupThinking,
  routeRegenerateGroupThinking,
  type NewRoute,
  type RoutePatch,
  apiKeyList,
  apiKeyCreate,
  apiKeyGet,
  apiKeyUpdate,
  apiKeyDelete,
  apiKeyRotate,
  apiKeyRebind,
  apiKeyReveal,
  apiKeyResetSpend,
  projectModels,
  projectCapabilities,
  projectSetWebFetch,
  projectSetWebSearch,
  projectSetMediaUnderstandingImage,
  projectSetMediaUnderstandingAudio,
  projectSetMediaGenerationImage,
  projectSetMediaGenerationSpeech,
  projectSetReversibleRedaction,
  projectRedactionList,
  projectRedactionCreate,
  projectRedactionUpdate,
  projectRedactionDelete,
  projectRedactionTest,
  projectCreate,
  projectDelete,
  projectGet,
  projectList,
  projectResetSpend,
  projectUpdate,
  workerModelList,
  workerModelDiscover,
  workerModelHubResolve,
  workerModelCard,
  workerModelAcceptLicense,
  workerModelProbeLocal,
  workerModelImportLocal,
  workerModelUpdate,
  workerModelDelete,
  workerModelCheckUpdate,
  workerDownloadList,
  workerDownloadEnqueue,
  workerDownloadPause,
  workerDownloadResume,
  workerDownloadRetry,
  workerDownloadCancel,
  workerStorageGc,
  workerComponentList,
  workerComponentInstall,
  workerComponentPreflight,
  workerComponentUninstall,
  workerDownloadSettingsGet,
  workerDownloadSettingsUpdate,
  workerHubCredentialsGet,
  workerHubCredentialsPut,
  workerHubCredentialsDelete,
  type ComponentInstallApiRequestWritable,
  type ComponentPreflightApiRequest,
  type WorkerComponentUninstallData,
  type HubCredentialInputWritable,
  workerSwitchRemote,
  workerList,
  workerCreate,
  workerGet,
  workerUpdate,
  workerDelete,
  workerDrain,
  workerActivate,
  workerDisable,
  workerRevoke,
  workerEnrollmentList,
  workerEnrollmentIssue,
  workerEnrollmentRevoke,
  workerCredentialsRotate,
  workerTasks,
  workerTelemetry,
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
  type ProjectView,
} from '#lib/generated/admin/index.js'
import type { StatsFilter, StatsWindow } from '#lib/types/stats.js'
import type { ResourceRange } from '#lib/types/runtime-resources.js'
import {
  apiBase,
  authenticatedFetch,
  decodeAdmin,
  getAuthState,
  isLicenseAcceptanceRequiredError,
  isResourceConflictError,
  isTauri,
  isWorkerQuotaExceededError,
  LicenseAcceptanceRequiredError,
  ResourceConflictError,
  restoreAuthentication,
  WorkerQuotaExceededError,
} from '#lib/auth.js'
import type { ConnectClientApplyPlan } from '#lib/connect-client-apply.js'
import type { ConnectClientApplyRequest, OmpOptions } from '#lib/connect.js'
import type { Locale } from '#lib/paraglide/runtime.js'
import type { UpdateChannel, UpdateReleaseNotes, UpdateStatus } from '#lib/product-update.js'
import type {
  ApiKey,
  ApiKeySpend,
  SpendResetPolicy,
  AudioUnderstandingOverride,
  CreateProject,
  EffectiveProjectConfigView,
  FeatureOverride,
  ImageUnderstandingOverride,
  MediaGenerationCapabilityConfig,
  Project,
  ProjectModel,
  ReversibleRedactionProjectOverride,
  UpdateProject,
  WebSearchOverride,
  ConversationTitleInput,
  ConversationTitleResult,
  CustomCurrency,
  GenerateProviderConfigGroupInput,
  GenerateProviderConfigGroupResult,
  PlatformLlmConfigView,
  UpdatePlatformLlmConfig,
  NewProviderCostPlan,
  ProviderAccountHoldResumeResult,
  ProviderCostPlan,
  CredentialMatch,
  CustomCredentialRule,
  CustomCredentialRuleInput,
  CredentialDiscoveryQuery,
  CredentialDiscoveryPage,
  CredentialHitDetail,
  CredentialHitReuseQuery,
  CredentialHitReuses,
  ProviderModelDetail,
  PreparedProviderModel,
  ProviderModelList,
  ProviderModelSelectionPolicy,
  ProviderModelSyncSummary,
  ProviderModelSyncState,
  UpdateProviderModelSyncState,
  ModelChangeQuery,
  ModelChangePage,
  ModelChangeRecord,
  CanonicalModelList,
  CreateApiKey,
  BindRouteInput,
  CreateRoute,
  CreateProvider,
  CreateWebProvider,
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
  Route,
  OAuthCallbackMode,
  OAuthCandidateConfiguration,
  OAuthSessionInitData,
  OAuthSessionReadyData,
  OAuthSessionStatusData,
  Provider,
  ProviderOAuthStatusData,
  TargetGroupThinkingRegenerateInput,
  TargetGroupThinkingResetInput,
  TargetRuntimeStatus,
  UpdateApiKey,
  UnbindRouteInput,
  UpdateRoute,
  UpdateProvider,
  UpdateWebProvider,
  ProviderMetadata,
  ProviderConfigurationPreview,
  ProviderConfigurationPreviewInput,
  ProviderConnectionCheckInput,
  ProviderConnectionCheckResult,
  WebAccessSettings,
  UpdateWebSearchConfig,
  MediaUnderstandingConfigView,
  MediaUnderstandingKind,
  UpdateMediaUnderstandingConfig,
  MediaGenerationConfig,
  MediaGenerationConfigView,
  MediaGenerationKind,
  EligibleMediaGenerationRoute,
  ThinkingLevel,
  ProviderAllowanceSnapshot,
  ProviderAllowanceGuardUpdate,
  ProviderAllowanceTarget,
  ProviderAllowanceResetRequest,
  ConfirmPluginUpdate,
  PluginPreview,
  MarketplaceInstallInput,
  MarketplaceProgress,
  ResourceBlocker,
  CreateWorkerRequest,
  CreateWorkerResponse,
  DeleteWorkerModelQuery,
  DrainWorkerRequest,
  EnqueueModelDownloadRequest,
  HubResolveApiRequest,
  HubResolveApiResponse,
  ImportLocalModelsApiRequest,
  IssueEnrollmentTokenRequest,
  ModelCardApiRequest,
  ModelCardApiResponse,
  ModelCheckUpdateResponse,
  ModelImportLocalResponse,
  ModelProbeLocalResponse,
  ProbeLocalModelsApiRequest,
  RecordLicenseAcceptanceRequest,
  RotateWorkerCredentialResponse,
  StorageGcApiRequest,
  StorageGcResponse,
  UpdateWorkerModelRequest,
  UpdateWorkerRequest,
  WorkerDetailView,
  WorkerDownloadSettings,
  WorkerEnrollmentTokenView,
  WorkerModelDiscoverQuery,
  WorkerModelDiscoverResponse,
  WorkerModelDownloadJobRecord,
  WorkerModelInventoryItem,
  WorkerSummaryView,
  WorkerTasksPage,
  WorkerTasksQuery,
  WorkerTelemetryHistoryView,
  WorkerTelemetryHistoryWindow,
} from '#lib/types.js'

export {
  isLicenseAcceptanceRequiredError,
  isResourceConflictError,
  isTauri,
  isWorkerQuotaExceededError,
  LicenseAcceptanceRequiredError,
  ResourceConflictError,
  WorkerQuotaExceededError,
}
export type { ResourceBlocker }

export interface ArtifactS3Settings {
  endpoint: string
  region: string
  bucket: string
  access_key_id: string
  secret_access_key: string
  session_token: string | null
  credentials_expires_at: number | null
}

export interface OutboundProxyEntry {
  id: string
  name: string
  url: string
}

export interface ProxySettings {
  proxies: OutboundProxyEntry[]
}

export interface SystemProxySummary {
  source: 'os' | 'env'
  detected_url: string | null
}

export interface ProxyIpProbeGroup {
  ip: string
  country_code: string | null
  services: string[]
}

export interface ProxyIpProbeResult {
  groups: ProxyIpProbeGroup[]
  failed_services: string[]
  total_services: number
  probed_at: string
}

export interface ProxyIpProbeRequest {
  proxy_mode?: string
  url?: string
}

export const PROXY_MODE_NONE = 'none'
export const PROXY_MODE_SYSTEM = 'system'

export interface ImageCompressionSettings {
  enabled: boolean
  tool_results_static: boolean
  budget_watermark: boolean
  min_source_bytes: number
  max_edge: number
  jpeg_quality: number
  trigger_total_bytes: number
  target_total_bytes: number
  keep_recent_turns: number
}

export const DEFAULT_IMAGE_COMPRESSION_SETTINGS: ImageCompressionSettings = {
  enabled: true,
  tool_results_static: true,
  budget_watermark: true,
  min_source_bytes: 256 * 1024,
  max_edge: 1568,
  jpeg_quality: 80,
  trigger_total_bytes: 24 * 1024 * 1024,
  target_total_bytes: 16 * 1024 * 1024,
  keep_recent_turns: 2,
}

export interface ArtifactSettings {
  client_base_url: string
  external_signed_downloads: boolean
  file_public_base_url: string | null
  s3: ArtifactS3Settings | null
  image_compression: ImageCompressionSettings
}

export type HttpMethod = 'DELETE' | 'GET' | 'PATCH' | 'POST' | 'PUT'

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

/** Send an authenticated API request, returning decoded data or rejecting on abort or API failure. */
export async function adminRequest<T>(
  method: HttpMethod,
  path: string,
  body?: unknown,
  retryOnUnauthorized = true,
  signal?: AbortSignal,
): Promise<T> {
  const headers = new Headers()
  if (method !== 'GET') headers.set('X-Stravia-CSRF', '1')
  if (body !== undefined) headers.set('Content-Type', 'application/json')
  const response = await authenticatedFetch(
    path,
    {
      method,
      headers,
      signal,
      body: body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body),
    },
    retryOnUnauthorized,
  )
  return decodeAdmin<T>(response)
}

const request = adminRequest

// OpenAPI 的 string 不能表达 TypeScript 的模板字面量；在 UI 边界收窄内置图标和 PNG。
function checkIcon(value: ProjectView): asserts value is ProjectView & Pick<Project, 'icon'> {
  const icon = value.icon
  if (
    icon !== undefined &&
    !['orbit', 'folder', 'box', 'code', 'rocket', 'globe', 'layers', 'flask-conical'].includes(icon) &&
    !icon.startsWith('data:image/png;base64,')
  ) {
    throw new Error('Invalid project icon')
  }
}

function projectView(value: ProjectView): Project {
  checkIcon(value)
  return value
}

function keyOptions(id: string, projectId?: string) {
  return { ...adminSdk, path: { api_key_id: id }, query: { project_id: projectId } }
}

async function prepareMarketplaceInstall(
  input: MarketplaceInstallInput,
  onProgress: (progress: MarketplaceProgress) => void,
  signal?: AbortSignal,
): Promise<PluginPreview> {
  const { response } = await pluginMarketplacePreviewInstall({
    ...adminSdk,
    body: input,
    signal,
    parseAs: 'stream',
    headers: { Accept: 'text/event-stream' },
  })
  if (!response.body || !response.headers.get('content-type')?.toLowerCase().startsWith('text/event-stream')) {
    throw new Error('Expected marketplace preview event stream')
  }
  const reader = response.body.getReader()
  const decoder = new TextDecoder()
  let buffer = ''
  let event = ''
  let data: string[] = []
  let preview: PluginPreview | undefined
  const dispatch = () => {
    if (data.length === 0) {
      event = ''
      return
    }
    const payload: unknown = JSON.parse(data.join('\n'))
    if (event === 'progress') onProgress(payload as MarketplaceProgress)
    else if (event === 'preview') preview = payload as PluginPreview
    else if (event === 'error') {
      const detail = payload as { code?: string; message?: string }
      const error = new Error(detail.message ?? 'Marketplace preparation failed') as Error & { code?: string }
      error.code = detail.code
      throw error
    }
    event = ''
    data = []
  }
  const line = (value: string) => {
    if (!value) {
      dispatch()
      return
    }
    if (value.startsWith(':')) return
    const colon = value.indexOf(':')
    const field = colon < 0 ? value : value.slice(0, colon)
    let fieldValue = colon < 0 ? '' : value.slice(colon + 1)
    if (fieldValue.startsWith(' ')) fieldValue = fieldValue.slice(1)
    if (field === 'event') event = fieldValue
    else if (field === 'data') data.push(fieldValue)
  }
  try {
    while (true) {
      const chunk = await reader.read()
      buffer += decoder.decode(chunk.value, { stream: !chunk.done })
      let end: number
      while ((end = buffer.indexOf('\n')) !== -1) {
        const current = buffer.slice(0, end)
        buffer = buffer.slice(end + 1)
        line(current.endsWith('\r') ? current.slice(0, -1) : current)
      }
      if (chunk.done) break
    }
    if (buffer) line(buffer.endsWith('\r') ? buffer.slice(0, -1) : buffer)
    dispatch()
    if (!preview) throw new Error('Marketplace preview stream ended without a preview')
    return preview
  } finally {
    await reader.cancel().catch(() => {})
    reader.releaseLock()
  }
}

export const admin = {
  /** Resolve the next UTC boundary without saving; rejects invalid schedules and aborted requests. */
  previewSpendReset: async (body: SpendResetPolicy, signal: AbortSignal) => {
    const data = accountData((await spendPreview({ ...adminSdk, body, signal })).data)
    requireAccountResult(present(data?.next_reset_at) && Number.isFinite(Date.parse(data.next_reset_at)))
    return data
  },
  userSpend: {
    get: async () => checkedSpend(accountData((await userQuotaSpendGet(adminSdk)).data)),
    removeLimit: async () =>
      checkedSpend(accountData((await userQuotaSpendUpdate({ ...adminSdk, body: { spend_limit: null } })).data), true),
  },
  userRpm: {
    get: async () => checkedRpm(accountData((await userQuotaRpmGet(adminSdk)).data)),
    removeLimit: async () =>
      checkedRpm(accountData((await userQuotaRpmUpdate({ ...adminSdk, body: { rpm_limit: null } })).data), true),
  },
  currency: {
    get: async (): Promise<CustomCurrency | null> =>
      checkedCurrency(accountData((await currencyGet(adminSdk)).data).custom),
    save: async (body: { symbol: string; usd_rate: string }): Promise<CustomCurrency | null> =>
      checkedCurrency(accountData((await currencySet({ ...adminSdk, body })).data).custom, true),
  },
  pluginSources: {
    list: async () => sourceSnapshot((await pluginSourceList(adminSdk)).data.data),
    preview: async (body: { url: string; fingerprint?: string | null }) =>
      (await pluginSourcePreview({ ...adminSdk, body })).data.data,
    confirm: async (body: { preview_id: string }) => (await pluginSourceConfirm({ ...adminSdk, body })).data.data,
    update: async (
      source_id: string,
      body: { enabled?: boolean; include_prerelease?: boolean; auto_update?: boolean },
    ) => (await pluginSourceUpdate({ ...adminSdk, path: { source_id }, body })).data.data,
    delete: async (source_id: string) => {
      await pluginSourceDelete({ ...adminSdk, path: { source_id } })
    },
    trustPreview: async (source_id: string) =>
      (await pluginSourceTrustPreview({ ...adminSdk, path: { source_id } })).data.data,
    trustConfirm: async (source_id: string, body: { preview_id: string }) =>
      (await pluginSourceTrustConfirm({ ...adminSdk, path: { source_id }, body })).data.data,
  },
  pluginMarketplace: {
    get: async () => marketSnapshot((await pluginMarketplaceGet(adminSdk)).data.data),
    refresh: async (body: { source_id?: string | null }) =>
      (await pluginMarketplaceRefresh({ ...adminSdk, body })).data.data,
    previewInstall: async (body: MarketplaceInstallInput) =>
      (await pluginMarketplacePreviewInstall({ ...adminSdk, body })).data.data,
    prepareInstall: prepareMarketplaceInstall,
  },
  vendorPlugins: {
    list: async () => pluginSnapshot((await pluginList(adminSdk)).data.data),
    import: async (file: File) =>
      (
        await pluginImport({
          ...adminSdk,
          body: file,
          bodySerializer: null,
          headers: {
            'Content-Type': file.name.toLowerCase().endsWith('.wasm.zst') ? 'application/zstd' : 'application/wasm',
          },
        })
      ).data.data,
    confirm: async (body: ConfirmPluginUpdate) => (await pluginConfirm({ ...adminSdk, body })).data.data,
    restoreBuiltin: async (vendor_id: string) => (await pluginRestore({ ...adminSdk, path: { vendor_id } })).data.data,
    uninstall: async (vendor_id: string) => {
      await pluginUninstall({ ...adminSdk, path: { vendor_id } })
    },
  },
  credentialProtection: {
    rules: async (signal?: AbortSignal) =>
      builtinSnapshot(redactionData((await redactionRules({ ...adminSdk, signal })).data)),
    setDisabledRules: async (ruleIds: string[]) => {
      const data = redactionData((await redactionDisable({ ...adminSdk, body: { rule_ids: ruleIds } })).data)
      if (!Array.isArray(data.rule_ids) || !data.rule_ids.every((id) => typeof id === 'string'))
        throw new Error('Invalid rule IDs')
      return data
    },
    discoveries: async (query: CredentialDiscoveryQuery = {}, signal?: AbortSignal): Promise<CredentialDiscoveryPage> =>
      discoveryPage(redactionData((await redactionDiscoveryList({ ...adminSdk, query, signal })).data)),
    hit: async (
      id: string,
      index: number,
      options: { reveal?: boolean } = {},
      signal?: AbortSignal,
    ): Promise<CredentialHitDetail> => {
      const detail = redactionData(
        (
          await redactionDiscoveryHit({
            ...adminSdk,
            path: { id, index: String(index) },
            query: options.reveal ? { reveal: true } : {},
            signal,
          })
        ).data,
      )
      if (detail.state === 'unavailable') {
        if ('text' in detail) throw new Error('Unexpected unavailable hit text')
      } else {
        if (!options.reveal && detail.masked !== true) throw new Error('Expected masked hit')
        if (detail.state !== 'available' || typeof detail.text !== 'string' || !Array.isArray(detail.matches))
          throw new Error('Incomplete hit')
      }
      return detail
    },
    reuses: async (
      id: string,
      query: CredentialHitReuseQuery = {},
      signal?: AbortSignal,
    ): Promise<CredentialHitReuses> =>
      reusePage(redactionData((await redactionDiscoveryReuses({ ...adminSdk, path: { id }, query, signal })).data)),
    test: async (text: string): Promise<{ matches: CredentialMatch[] }> =>
      redactionData((await redactionTest({ ...adminSdk, body: { text } })).data),
    customRules: {
      list: async (signal?: AbortSignal) =>
        customSnapshot(redactionData((await redactionCustomList({ ...adminSdk, signal })).data)),
      create: async (body: CustomCredentialRuleInput) =>
        ruleReceipt(redactionData((await redactionCustomCreate({ ...adminSdk, body })).data)),
      update: async (
        id: string,
        body: Omit<CustomCredentialRuleInput, 'spec'> & Partial<Pick<CustomCredentialRuleInput, 'spec'>>,
      ) => ruleReceipt(redactionData((await redactionCustomUpdate({ ...adminSdk, path: { id }, body })).data), id),
      delete: async (id: string) => {
        const result = receipt((await redactionCustomDelete({ ...adminSdk, path: { id } })).data)
        if (result.ok !== true || Object.keys(result).length !== 1) throw new Error('Invalid deletion receipt')
      },
    },
  },
  connectClients: {
    /** Discover eligible routes and search availability without invoking paid tools. */
    ompOptions: async (apiKey: string, signal?: AbortSignal): Promise<OmpOptions> =>
      snapshot.options(
        snapshot.unwrap((await connectClientsOmpOptions({ ...adminSdk, signal, body: { apiKey } })).data),
      ),
    preview: async (input: ConnectClientApplyRequest, signal?: AbortSignal): Promise<ConnectClientApplyPlan> =>
      snapshot.plan(
        snapshot.unwrap(
          (await connectClientsPreview({ ...adminSdk, signal, body: input as ClientInputWritable })).data,
        ),
      ),
    /** Issue a temporary setup link after confirmation. Reject aborted, failed or off-origin responses. */
    createPrompt: async (projectId: string, keyId: string, input: ConnectClientApplyRequest, signal: AbortSignal) => {
      const { url } = snapshot.unwrap(
        (
          await connectClientsPrompts({
            ...adminSdk,
            body: { projectId, keyId, input: input as ClientInputWritable },
            signal,
          })
        ).data,
      )
      signal.throwIfAborted()
      const link = new URL(url)
      if (
        !['https:', 'http:'].includes(link.protocol) ||
        link.origin !== new URL(input.host).origin ||
        link.username ||
        link.password
      ) {
        throw new Error('Invalid connection prompt URL')
      }
      return link.href
    },
  },
  modelChanges: {
    list: async (query: ModelChangeQuery = {}, signal?: AbortSignal): Promise<ModelChangePage> => {
      const { items, next_cursor } = (await modelChangeList({ ...adminSdk, query, signal })).data.data
      return { records: items as ModelChangeRecord[], next_cursor: next_cursor ?? null }
    },
    get: async (change_id: string, signal?: AbortSignal) =>
      (await modelChangeGet({ ...adminSdk, path: { change_id }, signal })).data.data as ModelChangeRecord,
  },
  providers: {
    descriptors: async ({ signal }: { signal?: AbortSignal } = {}) =>
      (await vendorList({ ...adminSdk, signal })).data.data.items as ProviderMetadata[],
    choices: async ({ signal }: { signal?: AbortSignal } = {}) =>
      (await vendorList({ ...adminSdk, signal, query: { selectable: true } })).data.data.items as ProviderMetadata[],
    list: async ({ signal }: { signal?: AbortSignal } = {}) =>
      (await providerList({ ...adminSdk, signal })).data.data.items as Provider[],
    create: async (body: CreateProvider) => (await providerCreate({ ...adminSdk, body })).data.data as Provider,
    previewConfiguration: async (body: ProviderConfigurationPreviewInput, signal?: AbortSignal) =>
      (await providerPreview({ ...adminSdk, body, signal })).data.data as ProviderConfigurationPreview,
    connectCopy: async (
      provider_id: string,
      request_id: string,
      copy_targets: boolean,
      input: CreateProvider,
      session_id?: string,
    ) => {
      const receipt = (
        await providerCopy({
          ...adminSdk,
          path: { provider_id },
          body: { request_id, copy_targets, input, session_id },
        })
      ).data.data
      return { ...receipt, provider: receipt.provider as Provider }
    },
    copyStatus: async (provider_id: string, request_id: string, signal?: AbortSignal) =>
      (await providerCopyStatus({ ...adminSdk, path: { provider_id, request_id }, signal })).data.data
        .provider as Provider,
    publishBindings: async () => {
      await providerPublishBindings(adminSdk)
    },
    update: async (provider_id: string, body: UpdateProvider) =>
      (await providerUpdate({ ...adminSdk, path: { provider_id }, body })).data.data as Provider,
    updateOAuth: async (provider_id: string, input: UpdateProvider, session_id: string) => {
      const result = (await providerUpdateOauth({ ...adminSdk, path: { provider_id }, body: { input, session_id } }))
        .data.data
      return { ...result, provider: result.provider as Provider }
    },
    delete: async (provider_id: string) => {
      await providerDelete({ ...adminSdk, path: { provider_id } })
    },
    test: async (provider_id: string, body: ProviderConnectionCheckInput = {}, signal?: AbortSignal) =>
      (await providerTest({ ...adminSdk, path: { provider_id }, body, signal })).data
        .data as ProviderConnectionCheckResult,
    testModels: async (provider_id: string, signal?: AbortSignal) =>
      (await providerTestModels({ ...adminSdk, path: { provider_id }, signal })).data.data.items,
    /** Fetch safe links (including retained appeal URLs) without resuming or updating query caches. */
    accountHoldLinks: async (provider_id: string, signal?: AbortSignal) =>
      (await providerAccountLinks({ ...adminSdk, path: { provider_id }, signal })).data.data,
    resumeAccountHold: async (provider_id: string, force = false) =>
      (await providerAccountResume({ ...adminSdk, path: { provider_id }, body: { force } })).data
        .data as ProviderAccountHoldResumeResult,
    clearModelAllowanceSuspensions: async (provider_id: string, model_id: string) => {
      await providerModelUnpause({ ...adminSdk, path: { provider_id }, query: { model_id } })
    },
    unpauseAllModels: async (provider_id: string) => {
      await providerModelUnpauseAll({ ...adminSdk, path: { provider_id } })
    },
    costPlans: async (provider_id: string, signal?: AbortSignal) =>
      (await providerCostList({ ...adminSdk, path: { provider_id }, signal })).data.data.items as ProviderCostPlan[],
    appendCostPlan: async (provider_id: string, body: NewProviderCostPlan) =>
      (await providerCostAppend({ ...adminSdk, path: { provider_id }, body })).data.data as ProviderCostPlan,
    models: async (provider_id: string, signal?: AbortSignal): Promise<ProviderModelList> => {
      const { items, allowance_suspensions } = (await providerModelList({ ...adminSdk, path: { provider_id }, signal }))
        .data.data
      return { models: items, allowance_suspensions } as ProviderModelList
    },
    syncModels: async (provider_id: string) =>
      (await providerModelSync({ ...adminSdk, path: { provider_id } })).data.data as ProviderModelSyncSummary,
    syncState: async (provider_id: string, signal?: AbortSignal) =>
      (await providerModelSyncState({ ...adminSdk, path: { provider_id }, signal })).data
        .data as ProviderModelSyncState,
    updateSyncState: async (provider_id: string, body: UpdateProviderModelSyncState) =>
      (await providerModelUpdateSyncState({ ...adminSdk, path: { provider_id }, body })).data
        .data as ProviderModelSyncState,
    prepareModel: async (provider_id: string, model_id: string, template_id?: string, signal?: AbortSignal) =>
      (await providerModelPrepare({ ...adminSdk, path: { provider_id }, body: { model_id, template_id }, signal })).data
        .data as PreparedProviderModel,
    model: async (provider_id: string, model_id: string, signal?: AbortSignal) =>
      (await providerModelGet({ ...adminSdk, path: { provider_id }, query: { model_id }, signal })).data
        .data as ProviderModelDetail,
    createManualModel: async (provider_id: string, model_id: string, metadataJson: string, template_id?: string) =>
      (
        await providerModelCreate({
          ...adminSdk,
          path: { provider_id },
          body: { model_id, metadata: JSON.parse(metadataJson), template_id },
        })
      ).data.data as ProviderModelDetail,
    updateModel: async (provider_id: string, model_id: string, changes: Record<string, unknown>, revision: number) =>
      (await providerModelUpdate({ ...adminSdk, path: { provider_id }, body: { model_id, revision, changes } })).data
        .data as ProviderModelDetail,
    updateModelSelection: async (
      provider_id: string,
      model_id: string,
      policy: ProviderModelSelectionPolicy,
      revision: number,
    ) =>
      (await providerModelSelect({ ...adminSdk, path: { provider_id }, body: { model_id, policy, revision } })).data
        .data as ProviderModelDetail,
    restoreModelSync: async (provider_id: string, model_id: string, fields: string[], revision: number) =>
      (await providerModelRestoreSync({ ...adminSdk, path: { provider_id }, body: { model_id, revision, fields } }))
        .data.data as ProviderModelDetail,
    deleteManualModel: async (provider_id: string, model_id: string) => {
      await providerModelDelete({ ...adminSdk, path: { provider_id }, query: { model_id } })
    },
    capabilities: async (provider_id: string, model_id: string, signal?: AbortSignal) =>
      (await providerModelCapabilities({ ...adminSdk, path: { provider_id }, query: { model_id }, signal })).data.data,
    oauthStatus: async (provider_id: string, signal?: AbortSignal) =>
      (await providerOauthStatus({ ...adminSdk, path: { provider_id }, signal })).data.data as ProviderOAuthStatusData,
    reconnectOAuth: async (provider_id: string) => {
      await providerOauthReconnect({ ...adminSdk, path: { provider_id } })
    },
    logoutOAuth: async (provider_id: string) => {
      await providerOauthLogout({ ...adminSdk, path: { provider_id } })
    },
    bindOAuth: async (provider_id: string, session_id: string) => {
      await providerOauthBind({ ...adminSdk, path: { provider_id }, body: { session_id } })
    },
    createOAuth: async (session_id: string, input: CreateProvider) =>
      (await providerCreateOauth({ ...adminSdk, body: { session_id, input } })).data.data.provider as Provider,
  },
  catalog: {
    canonicalModels: async (signal?: AbortSignal): Promise<CanonicalModelList> => {
      const { revision, generated_at, items } = (await catalogModels({ ...adminSdk, signal })).data.data
      return { revision, generated_at, models: items }
    },
  },
  webAccess: {
    kinds: { list: async () => (await webProviderKindList(adminSdk)).data.data },
    providers: {
      list: async () => (await webProviderList(adminSdk)).data.data,
      get: async (id: string) => (await webProviderGet({ ...adminSdk, path: { id } })).data.data,
      create: async (body: CreateWebProvider) => (await webProviderCreate({ ...adminSdk, body })).data.data,
      update: async (id: string, body: UpdateWebProvider) =>
        (await webProviderUpdate({ ...adminSdk, path: { id }, body })).data.data,
      delete: async (id: string) => {
        await webProviderDelete({ ...adminSdk, path: { id } })
      },
      test: async (id: string) => (await webProviderTest({ ...adminSdk, path: { id } })).data.data,
    },
    settings: {
      get: async () => accessSnapshot((await webAccessGet(adminSdk)).data.data),
      update: async (body: WebAccessSettings) =>
        accessSnapshot((await webAccessUpdate({ ...adminSdk, body })).data.data),
    },
  },
  webSearch: {
    config: {
      get: async () => searchSnapshot((await webSearchGet(adminSdk)).data.data),
      update: async (input: UpdateWebSearchConfig) =>
        searchSnapshot(
          (
            await webSearchUpdate({
              ...adminSdk,
              body: {
                ...input,
                backend: input.backend ? { kind: 'external', route_id: input.backend.route_id ?? null } : null,
              },
            })
          ).data.data,
        ),
    },
    externalRoutes: async () => routeSnapshot((await webSearchExternalRoutes(adminSdk)).data.data),
  },
  mediaUnderstanding: {
    get: async (): Promise<MediaUnderstandingConfigView> =>
      snapshot.understanding(snapshot.unwrap((await mediaUnderstandingGet(adminSdk)).data)),
    update: async (kind: MediaUnderstandingKind, input: UpdateMediaUnderstandingConfig & { revision: number }) =>
      snapshot.understanding(
        snapshot.unwrap((await mediaUnderstandingUpdate({ ...adminSdk, path: { kind }, body: input })).data),
      ),
  },
  mediaGeneration: {
    config: {
      get: async (): Promise<MediaGenerationConfigView> =>
        snapshot.generation(snapshot.unwrap((await mediaGenerationGet(adminSdk)).data)),
      update: async (input: MediaGenerationConfig & { revision: number }) =>
        snapshot.generation(snapshot.unwrap((await mediaGenerationUpdate({ ...adminSdk, body: input })).data)),
    },
    eligibleRoutes: async (kind: MediaGenerationKind = 'image'): Promise<EligibleMediaGenerationRoute[]> =>
      snapshot.generationRoutes(
        snapshot.unwrap((await mediaGenerationEligibleRoutes({ ...adminSdk, query: { kind } })).data),
      ),
  },
  oauth: {
    init: async (
      vendorId: string,
      channel: string,
      configuration: OAuthCandidateConfiguration,
      proxyMode: string,
      callbackMode: OAuthCallbackMode,
      locale: Locale,
    ) =>
      (
        await oauthInit({
          ...adminSdk,
          body: {
            vendor_id: vendorId,
            channel,
            proxy_mode: proxyMode,
            callback_mode: callbackMode,
            locale,
            ...configuration,
          },
        })
      ).data.data as OAuthSessionInitData,
    authenticateRefreshToken: async (
      vendorId: string,
      channel: string,
      configuration: OAuthCandidateConfiguration,
      proxyMode: string,
      refreshToken: string,
    ) =>
      (
        await oauthRefreshToken({
          ...adminSdk,
          body: { vendor_id: vendorId, channel, proxy_mode: proxyMode, ...configuration, refresh_token: refreshToken },
        })
      ).data.data as OAuthSessionReadyData,
    status: async (session_id: string, signal?: AbortSignal) =>
      (await oauthStatus({ ...adminSdk, path: { session_id }, signal })).data.data as OAuthSessionStatusData,
    cancel: async (session_id: string) => {
      await oauthCancel({ ...adminSdk, path: { session_id } })
    },
    updateProxy: async (session_id: string, proxy_mode: string) =>
      (await oauthProxy({ ...adminSdk, path: { session_id }, body: { proxy_mode } })).data
        .data as OAuthSessionStatusData,
    complete: async (session_id: string, type: 'callback_url' | 'manual', value: string) => {
      await oauthComplete({ ...adminSdk, path: { session_id }, body: { input: { type, value } } })
    },
  },
  models: {
    list: async () => (await routeList(adminSdk)).data.data.items as Route[],
    get: async (route_id: string, signal?: AbortSignal) =>
      (await routeGet({ ...adminSdk, path: { route_id }, signal })).data.data as Route,
    create: async (body: CreateRoute) =>
      (await routeCreate({ ...adminSdk, body: body as NewRoute })).data.data as Route,
    bind: async (body: BindRouteInput) => (await routeBind({ ...adminSdk, body })).data.data as Route,
    bindBatch: async (items: BindRouteInput[]) => {
      await routeBindBatch({ ...adminSdk, body: { items } })
    },
    unbind: async (body: UnbindRouteInput) => (await routeUnbind({ ...adminSdk, body })).data.data as Route | null,
    update: async (route_id: string, body: UpdateRoute) =>
      (await routeUpdate({ ...adminSdk, path: { route_id }, body: body as RoutePatch })).data.data as Route,
    delete: async (route_id: string) => {
      await routeDelete({ ...adminSdk, path: { route_id } })
    },
    resetThinkingMapping: async (route_id: string, target_id: string, level: ThinkingLevel) =>
      (await routeResetTargetThinking({ ...adminSdk, path: { route_id, target_id }, body: { level } })).data
        .data as Route,
    regenerateThinkingMap: async (route_id: string, target_id: string) =>
      (await routeRegenerateTargetThinking({ ...adminSdk, path: { route_id, target_id } })).data.data as Route,
    resetGroupThinkingMapping: async (route_id: string, body: TargetGroupThinkingResetInput) =>
      (await routeResetGroupThinking({ ...adminSdk, path: { route_id }, body })).data.data as Route,
    regenerateGroupThinkingMap: async (route_id: string, body: TargetGroupThinkingRegenerateInput) =>
      (await routeRegenerateGroupThinking({ ...adminSdk, path: { route_id }, body })).data.data as Route,
    targetStatuses: async (route_id: string) =>
      (await routeTargetStatuses({ ...adminSdk, path: { route_id } })).data.data.items as TargetRuntimeStatus[],
  },
  workers: {
    list: async ({ signal }: { signal?: AbortSignal } = {}) =>
      (await workerList({ ...adminSdk, signal })).data.data.items as WorkerSummaryView[],
    switchRemote: async (current_worker_id: string, target_worker_id: string, signal?: AbortSignal) => {
      await workerSwitchRemote({ ...adminSdk, body: { current_worker_id, target_worker_id }, signal })
    },
    create: async (input: CreateWorkerRequest, signal?: AbortSignal) =>
      (await workerCreate({ ...adminSdk, body: workerInput(input), signal })).data.data as CreateWorkerResponse,
    update: async (worker_id: string, input: UpdateWorkerRequest, signal?: AbortSignal) =>
      (await workerUpdate({ ...adminSdk, path: { worker_id }, body: workerInput(input), signal })).data
        .data as WorkerDetailView,
    delete: async (worker_id: string, signal?: AbortSignal) => {
      await workerDelete({ ...adminSdk, path: { worker_id }, signal })
    },
    drain: async (worker_id: string, body: DrainWorkerRequest = {}, signal?: AbortSignal) =>
      (await workerDrain({ ...adminSdk, path: { worker_id }, body, signal })).data.data as WorkerDetailView,
    get: async (worker_id: string, signal?: AbortSignal) =>
      (await workerGet({ ...adminSdk, path: { worker_id }, signal })).data.data as WorkerDetailView,
    activate: async (worker_id: string, signal?: AbortSignal) =>
      (await workerActivate({ ...adminSdk, path: { worker_id }, signal })).data.data as WorkerDetailView,
    disable: async (worker_id: string, signal?: AbortSignal) =>
      (await workerDisable({ ...adminSdk, path: { worker_id }, signal })).data.data as WorkerDetailView,
    revoke: async (worker_id: string, signal?: AbortSignal) =>
      (await workerRevoke({ ...adminSdk, path: { worker_id }, signal })).data.data as WorkerDetailView,
    rotateCredentials: async (worker_id: string, signal?: AbortSignal) =>
      (await workerCredentialsRotate({ ...adminSdk, path: { worker_id }, signal })).data
        .data as RotateWorkerCredentialResponse,
    enrollmentTokens: {
      list: async (worker_id: string, signal?: AbortSignal) =>
        (await workerEnrollmentList({ ...adminSdk, path: { worker_id }, signal })).data.data
          .items as WorkerEnrollmentTokenView[],
      create: async (worker_id: string, body: IssueEnrollmentTokenRequest = {}, signal?: AbortSignal) =>
        (await workerEnrollmentIssue({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
      revoke: async (worker_id: string, token_id: string, signal?: AbortSignal) => {
        await workerEnrollmentRevoke({ ...adminSdk, path: { worker_id, token_id }, signal })
      },
    },
    downloadSettings: {
      get: async ({ signal }: { signal?: AbortSignal } = {}) =>
        (await workerDownloadSettingsGet({ ...adminSdk, signal })).data.data,
      update: async (body: WorkerDownloadSettings, signal?: AbortSignal) =>
        (await workerDownloadSettingsUpdate({ ...adminSdk, body, signal })).data.data,
    },
    hubCredentials: {
      get: async ({ signal }: { signal?: AbortSignal } = {}) =>
        (await workerHubCredentialsGet({ ...adminSdk, signal })).data.data,
      put: async (body: HubCredentialInputWritable, signal?: AbortSignal) =>
        (await workerHubCredentialsPut({ ...adminSdk, body, signal })).data.data,
      delete: async (hub: HubCredentialInputWritable['hub'], signal?: AbortSignal) => {
        await workerHubCredentialsDelete({ ...adminSdk, path: { hub }, signal })
      },
    },
    listTasks: async (worker_id: string, query: WorkerTasksQuery = {}, signal?: AbortSignal) =>
      (
        await workerTasks({
          ...adminSdk,
          path: { worker_id },
          query: { cursor: query.cursor ?? undefined, limit: query.limit ?? undefined },
          signal,
        })
      ).data.data as WorkerTasksPage,
    telemetryHistory: async (worker_id: string, window: WorkerTelemetryHistoryWindow = '1h', signal?: AbortSignal) =>
      (await workerTelemetry({ ...adminSdk, path: { worker_id }, query: { window }, signal })).data
        .data as WorkerTelemetryHistoryView,
    components: {
      list: async (worker_id: string, signal?: AbortSignal) =>
        (await workerComponentList({ ...adminSdk, path: { worker_id }, signal })).data.data,
      preflight: async (
        worker_id: string,
        component_id: string,
        body: ComponentPreflightApiRequest = {},
        signal?: AbortSignal,
      ) => (await workerComponentPreflight({ ...adminSdk, path: { worker_id, component_id }, body, signal })).data.data,
      install: async (
        worker_id: string,
        component_id: string,
        body: ComponentInstallApiRequestWritable = {},
        signal?: AbortSignal,
      ) => (await workerComponentInstall({ ...adminSdk, path: { worker_id, component_id }, body, signal })).data.data,
      uninstall: async (
        worker_id: string,
        component_id: string,
        query: WorkerComponentUninstallData['query'] = {},
        signal?: AbortSignal,
      ) =>
        (await workerComponentUninstall({ ...adminSdk, path: { worker_id, component_id }, query, signal })).data.data,
    },
    models: {
      list: async (worker_id: string, signal?: AbortSignal) =>
        (await workerModelList({ ...adminSdk, path: { worker_id }, signal })).data.data as WorkerModelInventoryItem[],
      update: async (
        worker_id: string,
        engine_id: string,
        model_id: string,
        body: UpdateWorkerModelRequest,
        signal?: AbortSignal,
      ) =>
        (await workerModelUpdate({ ...adminSdk, path: { worker_id, engine_id, model_id }, body, signal })).data
          .data as WorkerModelInventoryItem,
      delete: async (
        worker_id: string,
        engine_id: string,
        model_id: string,
        query: DeleteWorkerModelQuery = {},
        signal?: AbortSignal,
      ) =>
        (await workerModelDelete({ ...adminSdk, path: { worker_id, engine_id, model_id }, query, signal })).data.data,
      checkUpdate: async (worker_id: string, engine_id: string, model_id: string, signal?: AbortSignal) =>
        (await workerModelCheckUpdate({ ...adminSdk, path: { worker_id, engine_id, model_id }, signal })).data
          .data as ModelCheckUpdateResponse,
      probeLocal: async (worker_id: string, body: ProbeLocalModelsApiRequest, signal?: AbortSignal) =>
        (await workerModelProbeLocal({ ...adminSdk, path: { worker_id }, body, signal })).data
          .data as ModelProbeLocalResponse,
      importLocal: async (worker_id: string, body: ImportLocalModelsApiRequest, signal?: AbortSignal) =>
        (await workerModelImportLocal({ ...adminSdk, path: { worker_id }, body, signal })).data
          .data as ModelImportLocalResponse,
      discover: async (worker_id: string, query: WorkerModelDiscoverQuery = {}, signal?: AbortSignal) =>
        (await workerModelDiscover({ ...adminSdk, path: { worker_id }, query, signal })).data
          .data as WorkerModelDiscoverResponse,
      hubResolve: async (worker_id: string, body: HubResolveApiRequest, signal?: AbortSignal) =>
        (await workerModelHubResolve({ ...adminSdk, path: { worker_id }, body, signal })).data
          .data as HubResolveApiResponse,
      card: async (worker_id: string, body: ModelCardApiRequest, signal?: AbortSignal) =>
        (await workerModelCard({ ...adminSdk, path: { worker_id }, body, signal })).data.data as ModelCardApiResponse,
      acceptLicense: async (worker_id: string, body: RecordLicenseAcceptanceRequest, signal?: AbortSignal) =>
        (await workerModelAcceptLicense({ ...adminSdk, path: { worker_id }, body, signal })).data.data,
    },
    storageGc: async (worker_id: string, body: StorageGcApiRequest = {}, signal?: AbortSignal) =>
      (await workerStorageGc({ ...adminSdk, path: { worker_id }, body, signal })).data.data as StorageGcResponse,
    downloads: {
      list: async (worker_id: string, signal?: AbortSignal) =>
        (await workerDownloadList({ ...adminSdk, path: { worker_id }, signal })).data
          .data as WorkerModelDownloadJobRecord[],
      enqueue: async (worker_id: string, body: EnqueueModelDownloadRequest, signal?: AbortSignal) =>
        (await workerDownloadEnqueue({ ...adminSdk, path: { worker_id }, body, signal })).data
          .data as WorkerModelDownloadJobRecord,
      pause: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
        (await workerDownloadPause({ ...adminSdk, path: { worker_id, job_id }, signal })).data
          .data as WorkerModelDownloadJobRecord,
      resume: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
        (await workerDownloadResume({ ...adminSdk, path: { worker_id, job_id }, signal })).data
          .data as WorkerModelDownloadJobRecord,
      retry: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
        (await workerDownloadRetry({ ...adminSdk, path: { worker_id, job_id }, signal })).data
          .data as WorkerModelDownloadJobRecord,
      cancel: async (worker_id: string, job_id: string, signal?: AbortSignal) =>
        (await workerDownloadCancel({ ...adminSdk, path: { worker_id, job_id }, signal })).data
          .data as WorkerModelDownloadJobRecord,
    },
  },
  projects: {
    /** Active client models for this project. Rejects unavailable projects instead of querying global settings. */
    models: async (id: string) =>
      (await projectModels({ ...adminSdk, path: { project_id: id } })).data.data as ProjectModel[],
    list: async () => (await projectList(adminSdk)).data.data.items.map(projectView),
    get: async (id: string) => projectView((await projectGet({ ...adminSdk, path: { project_id: id } })).data.data),
    create: async (body: CreateProject) => projectView((await projectCreate({ ...adminSdk, body })).data.data),
    update: async (id: string, body: UpdateProject) =>
      projectView((await projectUpdate({ ...adminSdk, path: { project_id: id }, body })).data.data),
    delete: async (id: string) => {
      await projectDelete({ ...adminSdk, path: { project_id: id } })
    },
    resetSpend: async (id: string): Promise<ApiKeySpend> =>
      (await projectResetSpend({ ...adminSdk, path: { project_id: id } })).data.data,
    effectiveConfig: async (id: string) =>
      projectWebSnapshot(
        snapshot.unwrap(
          (await projectCapabilities({ ...adminSdk, path: { project_id: id } })).data,
        ) as EffectiveProjectConfigView,
        id,
      ),
    features: {
      updateWebFetch: async (id: string, body: FeatureOverride<{ enabled: boolean }>) =>
        projectWebSnapshot(
          (await projectSetWebFetch({ ...adminSdk, path: { project_id: id }, body })).data
            .data as EffectiveProjectConfigView,
          id,
        ),
      updateWebSearch: async (id: string, body: FeatureOverride<WebSearchOverride>) =>
        projectWebSnapshot(
          (await projectSetWebSearch({ ...adminSdk, path: { project_id: id }, body })).data
            .data as EffectiveProjectConfigView,
          id,
        ),
      updateMediaUnderstandingImage: async (id: string, body: FeatureOverride<ImageUnderstandingOverride>) =>
        projectWebSnapshot(
          snapshot.unwrap(
            (await projectSetMediaUnderstandingImage({ ...adminSdk, path: { project_id: id }, body })).data,
          ) as EffectiveProjectConfigView,
          id,
        ),
      updateMediaUnderstandingAudio: async (id: string, body: FeatureOverride<AudioUnderstandingOverride>) =>
        projectWebSnapshot(
          snapshot.unwrap(
            (await projectSetMediaUnderstandingAudio({ ...adminSdk, path: { project_id: id }, body })).data,
          ) as EffectiveProjectConfigView,
          id,
        ),
      updateMediaGenerationImage: async (id: string, body: FeatureOverride<MediaGenerationCapabilityConfig>) =>
        projectWebSnapshot(
          snapshot.unwrap(
            (await projectSetMediaGenerationImage({ ...adminSdk, path: { project_id: id }, body })).data,
          ) as EffectiveProjectConfigView,
          id,
        ),
      updateMediaGenerationSpeech: async (id: string, body: FeatureOverride<MediaGenerationCapabilityConfig>) =>
        projectWebSnapshot(
          snapshot.unwrap(
            (await projectSetMediaGenerationSpeech({ ...adminSdk, path: { project_id: id }, body })).data,
          ) as EffectiveProjectConfigView,
          id,
        ),
      updateReversibleRedaction: async (id: string, body: FeatureOverride<ReversibleRedactionProjectOverride>) =>
        (await projectSetReversibleRedaction({ ...adminSdk, path: { project_id: id }, body })).data
          .data as EffectiveProjectConfigView,
    },
    redaction: {
      customRules: {
        list: async (project_id: string): Promise<CustomCredentialRule[]> =>
          (await projectRedactionList({ ...adminSdk, path: { project_id } })).data.data,
        create: async (project_id: string, body: CustomCredentialRuleInput): Promise<CustomCredentialRule> =>
          (await projectRedactionCreate({ ...adminSdk, path: { project_id }, body })).data.data,
        update: async (
          project_id: string,
          rule_id: string,
          body: CustomCredentialRuleInput,
        ): Promise<CustomCredentialRule> =>
          (await projectRedactionUpdate({ ...adminSdk, path: { project_id, rule_id }, body })).data.data,
        delete: async (project_id: string, rule_id: string) => {
          await projectRedactionDelete({ ...adminSdk, path: { project_id, rule_id } })
        },
      },
      test: async (project_id: string, text: string) =>
        (await projectRedactionTest({ ...adminSdk, path: { project_id }, body: { text } })).data.data,
    },
  },
  apiKeys: {
    list: async (): Promise<ApiKey[]> => checkedKeyPage(accountData((await apiKeyList(adminSdk)).data)),
    listByProject: async (project_id: string): Promise<ApiKey[]> =>
      checkedKeyPage(accountData((await apiKeyList({ ...adminSdk, query: { project_id } })).data)),
    get: async (projectId: string, id: string): Promise<ApiKey> =>
      (await apiKeyGet(keyOptions(id, projectId))).data.data,
    create: async (body: CreateApiKey, project_id?: string) =>
      (await apiKeyCreate({ ...adminSdk, query: { project_id }, body })).data.data,
    update: async (id: string, body: UpdateApiKey, projectId?: string): Promise<ApiKey> =>
      (await apiKeyUpdate({ ...keyOptions(id, projectId), body })).data.data,
    rotate: async (id: string, key: string, projectId?: string) =>
      (await apiKeyRotate({ ...keyOptions(id, projectId), body: { key } })).data.data.key,
    reveal: async (id: string, projectId?: string, signal?: AbortSignal) =>
      (await apiKeyReveal({ ...keyOptions(id, projectId), signal })).data.data.key,
    rebind: async (id: string, project_id: string): Promise<ApiKey> =>
      (await apiKeyRebind({ ...adminSdk, path: { api_key_id: id }, body: { project_id } })).data.data,
    delete: async (id: string, projectId?: string) => {
      await apiKeyDelete(keyOptions(id, projectId))
    },
    resetSpend: async (id: string, projectId?: string): Promise<ApiKeySpend> =>
      (await apiKeyResetSpend(keyOptions(id, projectId))).data.data,
  },
  observations: {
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
        (await observationInteractionEvents({ ...adminSdk, signal, path: { id }, query: { ...query, project_id } }))
          .data,
        'events',
      ),
    contents: async (
      ids: number[],
      etag: string | null,
      project_id?: string,
      onReplay?: () => void,
      signal?: AbortSignal,
    ): Promise<ObservationContentsResponse> => {
      const { data, response, error } = await observationContents({
        ...adminSdk,
        signal,
        ...(onReplay ? { fetch: observationFetch(onReplay) } : {}),
        throwOnError: false,
        query: { ids: ids.join(','), project_id },
        headers: etag === null ? {} : { 'If-None-Match': etag },
        cache: 'no-store',
      })
      if (!response) throw error instanceof Error ? error : new Error('Observation request failed')
      if (response.status === 304 && etag !== null && response.headers.get('ETag') === etag)
        return { status: 'not-modified' }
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
  },
  performance: {
    recordingState: async (signal?: AbortSignal) =>
      observationData<PerformanceRecordingState>(
        (await performanceRecording({ ...adminSdk, signal })).data,
        'recording',
      ),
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
  },
  stats: {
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
        (
          await readReport(
            statsSeries({ ...adminSdk, query: { ...statsQuery(window, filter), bucket } }),
            reports.series,
          )
        ).data,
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
  },
  allowances: {
    list: async ({ signal }: { signal?: AbortSignal } = {}) =>
      (await providerAllowanceList({ ...adminSdk, signal })).data.data.items as ProviderAllowanceTarget[],
    get: async (provider_id: string, signal?: AbortSignal) =>
      (await providerAllowanceGet({ ...adminSdk, path: { provider_id }, signal })).data
        .data as ProviderAllowanceSnapshot | null,
    refresh: async (provider_id: string) =>
      (await providerAllowanceRefresh({ ...adminSdk, path: { provider_id } })).data.data as ProviderAllowanceSnapshot,
    reset: async (provider_id: string, body: ProviderAllowanceResetRequest) =>
      (await providerAllowanceReset({ ...adminSdk, path: { provider_id }, body })).data.data,
    replaceGuards: async (provider_id: string, keys: string[]) =>
      (await providerAllowanceGuards({ ...adminSdk, path: { provider_id }, body: { keys } })).data
        .data as ProviderAllowanceGuardUpdate,
  },
  settings: {
    proxy: async (): Promise<ProxySettings> => {
      const value = await request<string | null>('GET', '/settings/outbound_proxy')
      if (value === null) return { proxies: [] }
      const parsed = JSON.parse(value) as Partial<ProxySettings>
      return { proxies: Array.isArray(parsed.proxies) ? parsed.proxies : [] }
    },
    saveProxy: (settings: ProxySettings) =>
      request<void>('PUT', '/settings/outbound_proxy', { value: JSON.stringify(settings) }),
    systemProxy: () => request<SystemProxySummary>('GET', '/settings/outbound-proxy/system'),
    probeProxy: (input: ProxyIpProbeRequest) =>
      request<ProxyIpProbeResult>('POST', '/settings/outbound-proxy/probe', input),
    artifacts: async (): Promise<ArtifactSettings> => {
      const value = await request<string | null>('GET', '/settings/artifact_settings')
      if (value === null) {
        return {
          client_base_url: '',
          external_signed_downloads: false,
          file_public_base_url: null,
          s3: null,
          image_compression: { ...DEFAULT_IMAGE_COMPRESSION_SETTINGS },
        }
      }
      const parsed = JSON.parse(value) as Partial<ArtifactSettings>
      return {
        client_base_url: parsed.client_base_url ?? '',
        external_signed_downloads: parsed.external_signed_downloads ?? false,
        file_public_base_url: parsed.file_public_base_url ?? null,
        s3: parsed.s3 ?? null,
        image_compression: { ...DEFAULT_IMAGE_COMPRESSION_SETTINGS, ...parsed.image_compression },
      }
    },
    saveArtifacts: (settings: ArtifactSettings) =>
      request<void>('PUT', '/settings/artifact_settings', { value: JSON.stringify(settings) }),
    get: (key: string) => request<string | null>('GET', `/settings/${key}`),
    set: (key: string, value: string) => request<void>('PUT', `/settings/${key}`, { value }),
    status: () => readReport(systemStatus(adminSdk), reports.status),
  },
  updates: {
    get: () => request<UpdateStatus>('GET', '/updates'),
    notes: (version?: string) =>
      request<UpdateReleaseNotes>(
        'GET',
        version ? `/updates/notes?version=${encodeURIComponent(version)}` : '/updates/notes',
      ),
    check: (mode: 'automatic' | 'manual') => request<UpdateStatus>('POST', '/updates/check', { mode }),
    setChannel: (channel: UpdateChannel) => request<UpdateStatus>('PUT', '/updates/channel', { channel }),
    skip: (version: string | null) => request<UpdateStatus>('PUT', '/updates/skipped-version', { version }),
  },
  platformLlm: {
    get: async (): Promise<PlatformLlmConfigView> =>
      snapshot.taskModel(snapshot.unwrap((await platformLlmGet(adminSdk)).data)),
    update: async (data: UpdatePlatformLlmConfig) =>
      snapshot.taskModel(snapshot.unwrap((await platformLlmUpdate({ ...adminSdk, body: data })).data)),
    generateConversationTitle: async (data: ConversationTitleInput): Promise<ConversationTitleResult> =>
      snapshot.title(snapshot.unwrap((await platformLlmConversationTitle({ ...adminSdk, body: data })).data)),
    generateProviderConfigGroup: async (
      data: GenerateProviderConfigGroupInput,
    ): Promise<GenerateProviderConfigGroupResult> =>
      snapshot.group(snapshot.unwrap((await platformLlmProviderConfigGroup({ ...adminSdk, body: data })).data)),
  },
  capabilities: { get: () => readReport(systemCapabilities(adminSdk), reports.capabilities) },
}

// 仅缓存已登录账号的显示信息，不把会话或权限判断放入查询缓存。
export const adminIdentityQuery = {
  queryKey: ['admin-identity'] as const,
  queryFn: async () => {
    const state = await restoreAuthentication(await getAuthState())
    return state.mode === 'server' && state.authenticated ? { username: state.username } : null
  },
}

export const capabilitiesQueryKey = ['capabilities'] as const

export function capabilitiesQueryOptions() {
  return { queryKey: capabilitiesQueryKey, queryFn: admin.capabilities.get, staleTime: 60_000, retry: false }
}

export function productUpdateNotesQueryOptions(
  channel: UpdateChannel,
  targetVersion: string | undefined,
  enabled: boolean,
) {
  const normalizedVersion = targetVersion?.trim() || undefined
  return {
    queryKey: ['product-update-notes', channel, normalizedVersion] as const,
    queryFn: () => admin.updates.notes(normalizedVersion),
    enabled,
    staleTime: 5 * 60_000,
    retry: false,
  }
}

export const platformLlmQueryKey = ['platform-llm-config'] as const

export function platformLlmQueryOptions() {
  return { queryKey: platformLlmQueryKey, queryFn: admin.platformLlm.get, staleTime: 60_000 }
}

const routeCatalogKeys = [
  ['models'],
  ['project-models'],
  ['media-generation-eligible-routes'],
  ['media-generation-config'],
  ['project-effective-config'],
  ['web-search-external-routes'],
  platformLlmQueryKey,
]

// 同一 QueryClient 的编辑器共享核实状态。只接受真实读取，乐观更新不能解除写锁。
type VerificationGroup = { pending: SvelteSet<string>; required: Map<string, Set<string>> }
const providerVerifications = new WeakMap<QueryClient, Map<string, VerificationGroup>>()
const listScopes = [
  'currency',
  'user-spend',
  'providers',
  'workers',
  'worker-hub-credentials',
  'worker-download-settings',
  'web-search-config',
  'web-access-settings',
  'media-understanding-config',
  'media-generation-config',
  'platform-llm-config',
]
function verificationGroup(client: QueryClient, scope: string) {
  const groups = providerVerifications.get(client) ?? new Map<string, VerificationGroup>()
  if (!providerVerifications.has(client)) {
    providerVerifications.set(client, groups)
    client.getQueryCache().subscribe((event) => {
      const queryKey = event.query.queryKey as QueryKey
      if (event.type === 'updated' && event.action.type === 'error') {
        const details = groups.get('worker')
        if (details?.pending.size) handleMissingWorker(client, details, queryKey, event.action.error)
        return
      }
      const success = event.type === 'updated' && event.action.type === 'success' && !event.action.manual
      const inactive =
        event.type === 'removed' ||
        ((event.type === 'observerRemoved' || event.type === 'observerOptionsUpdated') && !event.query.isActive())
      if (!success && !inactive) return
      const { queryHash } = event.query
      for (const [name, { pending, required }] of groups) {
        for (const id of pending) {
          const primary =
            queryKey[0] === name &&
            (listScopes.includes(name) ? queryKey.length === 1 : queryKey.length === 2 && queryKey[1] === id)
          // 主快照必须真实回读；停用或卸载的次级快照保留失效状态，由下次挂载重新读取。
          if (!success && primary) continue
          const remaining = required.get(id)
          if (remaining) {
            if (success && name === 'currency' && queryKey[0] === 'api-keys' && !hasKeyBalances(event.query.state.data))
              continue
            if (!remaining.delete(queryHash)) continue
            if (inactive && event.type !== 'removed') event.query.invalidate()
            if (remaining.size) continue
            required.delete(id)
          } else if (!primary) continue
          pending.delete(id)
        }
      }
    })
  }
  const existing = groups.get(scope)
  if (existing) return existing
  const group: VerificationGroup = { pending: new SvelteSet(), required: new Map() }
  groups.set(scope, group)
  return group
}
export function pendingProviderWrites(client: QueryClient, scope = 'providers'): SvelteSet<string> {
  return verificationGroup(client, scope).pending
}

// 每个活跃查询独立核实，包括同一前缀下不同统计窗口。次级视图退出后不再阻塞当前写入。
export async function verifyProviderSnapshot(client: QueryClient, scope: string, id: string, others: QueryKey[] = []) {
  const key = listScopes.includes(scope) ? [scope] : [scope, id]
  const keys = [key, ...others]
  const { pending, required } = verificationGroup(client, scope)
  const remaining = required.get(id) ?? new Set<string>()
  for (const queryKey of keys) {
    for (const query of client.getQueryCache().findAll({ queryKey, type: 'active' })) remaining.add(query.queryHash)
  }
  const main = client.getQueryCache().find({ queryKey: key, exact: true })
  if (main) remaining.add(main.queryHash)
  if (remaining.size) required.set(id, remaining)
  pending.add(id)
  await Promise.all(keys.map((queryKey) => client.cancelQueries({ queryKey })))
  await refreshSnapshots(client, keys)
  return pending.has(id) ? 'stale' : 'refreshed'
}

// 按缓存和主资源隔离。卸载不会放弃写锁，只有校验过的真实 GET 可以解除核实锁。
const webFailures = new WeakMap<QueryClient, SvelteMap<string, unknown>>()
export function webWriter(
  client: QueryClient,
  scope:
    | 'web-search-config'
    | 'web-access-settings'
    | 'project-effective-config'
    | 'media-understanding-config'
    | 'media-generation-config'
    | 'platform-llm-config',
) {
  const verifying = pendingProviderWrites(client, scope)
  const writing = pendingProviderWrites(client, scope + '-writing')
  const failures = webFailures.get(client) ?? new SvelteMap<string, unknown>()
  webFailures.set(client, failures)
  const locked = (id = '') => writing.has(id) || verifying.has(id)
  return {
    locked,
    verifying,
    writing,
    failure: (id = '') => failures.get(scope + ':' + id),
    async save<T>(id: string, action: () => Promise<T>, onVerify?: () => void) {
      if (locked(id)) throw new Error('Web settings refresh required')
      const queryKey = id ? [scope, id] : [scope]
      writing.add(id)
      failures.delete(scope + ':' + id)
      try {
        const result = await action()
        await client.cancelQueries({ queryKey, exact: true })
        client.setQueryData(queryKey, result)
        return result
      } catch (error) {
        failures.set(scope + ':' + id, error)
        if (
          workerNeedsVerification(error) ||
          (error && typeof error === 'object' && 'status' in error && error.status === 409)
        ) {
          // 先安装跨挂载核实锁，再释放导航守卫；回读失败不得永久阻止离开。
          onVerify?.()
          const refresh = verifyProviderSnapshot(client, scope, id)
          writing.delete(id)
          // 媒体表单的提交 Promise 只覆盖写操作，不把回读挂到关闭和导航守卫上。
          if (
            scope === 'media-understanding-config' ||
            scope === 'media-generation-config' ||
            scope === 'platform-llm-config'
          ) {
            void refresh.catch((cause: unknown) => failures.set(scope + ':' + id, cause))
          } else await refresh
        }
        throw error
      } finally {
        writing.delete(id)
      }
    },
  }
}

// 节点策略是整体替换，表单中清空的可选值应省略，不发送 null。
function workerInput<T extends UpdateWorkerRequest>(input: T) {
  const policy = input.node_policy
  const node_policy = policy
    ? (Object.fromEntries(Object.entries(policy).filter(([, value]) => value != null)) as WorkerPolicyInput)
    : undefined
  return { ...input, node_policy }
}

type WorkerWriteScope =
  'worker-downloads' | 'worker-models' | 'worker-components' | 'worker-download-settings' | 'worker-hub-credentials'

// 操作中与待核实分开，避免旧 GET 或切页后另一个编辑器提前解锁。
// 在组件初始化时取得两个集合。在 $derived 内首次创建 SvelteSet 会漏订阅第一次写入。
export function workerWriteGuard(client: QueryClient, scope: WorkerWriteScope) {
  const verifying = pendingProviderWrites(client, scope)
  const writing = pendingProviderWrites(client, scope + '-writing')
  return (id: string) => verifying.has(id) || writing.has(id)
}
export async function runWorkerWrite(
  client: QueryClient,
  scope: WorkerWriteScope,
  id: string,
  write: () => Promise<unknown>,
): Promise<'stale' | 'refreshed' | undefined> {
  const writing = pendingProviderWrites(client, scope + '-writing')
  if (writing.has(id) || pendingProviderWrites(client, scope).has(id)) return
  writing.add(id)
  try {
    await write()
    return await verifyProviderSnapshot(client, scope, id)
  } catch (error) {
    if (workerNeedsVerification(error)) await verifyProviderSnapshot(client, scope, id)
    throw error
  } finally {
    writing.delete(id)
  }
}

// 账号冲突表示基线已经变化；节点的 resource_in_use 则需要保留阻塞详情和确认入口。
export function accountNeedsVerification(error: unknown) {
  return (
    (error !== null && typeof error === 'object' && 'status' in error && error.status === 409) ||
    workerNeedsVerification(error)
  )
}

export function workerNeedsVerification(error: unknown) {
  if (error && typeof error === 'object') {
    if ('commit_state' in error && error.commit_state != null) return error.commit_state !== 'none'
    if ('status' in error && typeof error.status === 'number' && error.status < 500) return false
  }
  return true
}

// 复用切换核实锁；凭据操作还需核实登记令牌清单。SSE 写缓存不能解除锁。
export async function verifyWorkerFailure(client: QueryClient, error: unknown, id?: string, operation?: 'rotation') {
  if (!workerNeedsVerification(error)) return
  if (operation === 'rotation' && id) {
    await refreshRotatedCredential(client, id)
    return
  }
  await verifyProviderSnapshot(
    client,
    'workers',
    id ?? '',
    id
      ? [
          ['worker', id],
          ['worker-enrollment-tokens', id],
        ]
      : [],
  )
}

// 轮换已成功或结果不明；核实用的 GET 即使返回 commit_state=none 也不能改变写入结果。
export async function refreshRotatedCredential(client: QueryClient, id: string) {
  // 详情是轮换的主快照，不是列表的临时附属查询。卸载、缓存回收均不能代替真实 GET。
  await Promise.all([
    verifyProviderSnapshot(client, 'worker', id),
    client.invalidateQueries({ queryKey: ['workers'], exact: true }),
  ])
  return !workerSwitchPending(client, id)
}

// 写入期间的普通轮询不能被当作写后核实。请求完成后再交给快照锁。
const switching = new SvelteSet<QueryClient>()
// 全局槽位写入与单节点轮换分开；不指定节点时只用于展示汇总核实入口。
export function workerSlotPending(client: QueryClient) {
  return switching.has(client) || verificationGroup(client, 'workers').pending.size > 0
}
export function workerSwitchPending(client: QueryClient, target?: string | readonly string[]) {
  if (workerSlotPending(client)) return true
  const details = verificationGroup(client, 'worker').pending
  if (target === undefined) return details.size > 0
  return typeof target === 'string' ? details.has(target) : target.some((id) => details.has(id))
}

export function workerDetailQueryOptions(workerId: string) {
  return {
    queryKey: ['worker', workerId] as const,
    queryFn: ({ queryKey: [, id], signal }: { queryKey: readonly ['worker', string]; signal: AbortSignal }) =>
      admin.workers.get(id, signal),
  }
}

// 手动核实和自动回读都经过 QueryCache 的最终错误事件。仅真实的详情 404 能证明节点已删除。
function handleMissingWorker(client: QueryClient, details: VerificationGroup, key: QueryKey, error: unknown) {
  if (key.length !== 2 || key[0] !== 'worker' || typeof key[1] !== 'string') return
  if (!error || typeof error !== 'object' || !('status' in error) || error.status !== 404) return
  if (!details.pending.delete(key[1])) return
  details.required.delete(key[1])
  client.setQueryData(key, null)
  void client.invalidateQueries({ queryKey: ['workers'], exact: true })
}

// 核实锁比查询缓存长寿。始终按待核实 ID 发起真实读取，不能复用当前页面路由参数。
async function verifyPendingDetail(client: QueryClient, id: string) {
  try {
    await client.fetchQuery({ ...workerDetailQueryOptions(id), staleTime: 0, retry: false })
  } catch {
    // QueryCache 已处理 404；其他失败保留锁，由核实入口提示用户稍后重试。
    return
  }
}

export async function refreshWorkerSwitch(client: QueryClient, workerIds?: readonly string[]) {
  const { pending, required } = verificationGroup(client, 'workers')
  const details = verificationGroup(client, 'worker').pending
  const reads: Promise<void>[] = []
  for (const id of details) {
    if (workerIds === undefined || workerIds.includes(id)) reads.push(verifyPendingDetail(client, id))
  }
  if (pending.size)
    reads.push(
      client.refetchQueries(
        {
          type: 'active',
          predicate: ({ queryKey, queryHash }) => {
            if (queryKey.length === 1 && queryKey[0] === 'workers') return true
            for (const hashes of required.values()) if (hashes.has(queryHash)) return true
            return false
          },
        },
        { cancelRefetch: false },
      ),
    )
  await Promise.all(reads)
}

type WorkerSlotIntent = { kind: 'release' } | { kind: 'switch'; target: string; signal?: AbortSignal }

export async function changeWorkerSlot(client: QueryClient, current: string, intent: WorkerSlotIntent) {
  const blocked = () =>
    workerSwitchPending(client, current) || (intent.kind === 'switch' && workerSwitchPending(client, intent.target))
  if (blocked()) return 'stale'
  switching.add(client)
  let uncertain = false
  try {
    if (intent.kind === 'release') {
      // 正常停用后由调用方完成本机启用或注册流程，再统一刷新。
      await admin.workers.disable(current)
      return 'released'
    }
    await admin.workers.switchRemote(current, intent.target, intent.signal)
  } catch (error) {
    if (error && typeof error === 'object') {
      if ('commit_state' in error) {
        if (error.commit_state === 'none') throw error
      } else if ('status' in error && typeof error.status === 'number' && error.status < 500) {
        // 配额等专用客户端错误已从信封转换。
        throw error
      }
    }
    uncertain = true
  } finally {
    switching.delete(client)
  }
  const details: QueryKey[] = [['worker', current]]
  if (intent.kind === 'switch') details.push(['worker', intent.target])
  const verified = await verifyProviderSnapshot(client, 'workers', current, details)
  return verified === 'stale' || blocked() ? 'stale' : uncertain ? 'verify' : 'switched'
}

// 失效前中止旧清单读取；非活动查询不会自动重取，不能让迟到的结果清掉失效标记。
export async function refreshProviderConnection(queryClient: QueryClient, id: string) {
  const models = ['provider-models', id]
  await queryClient.cancelQueries({ queryKey: models })
  return refreshSnapshots(queryClient, [['providers'], models])
}

export async function invalidateRouteCatalogs(client: QueryClient, options?: { throwOnError: boolean }) {
  const result = await refreshSnapshots(client, routeCatalogKeys)
  if (options?.throwOnError && result === 'stale') throw new Error('Route refresh failed')
}

/** 只捕获写入阶段的已提交错误，读取失败不能重放写入。 */
export async function commitRoute<T>(
  client: QueryClient,
  write: () => Promise<T>,
  keys: QueryKey[] = [],
  advance?: () => void,
) {
  let value: T | undefined
  let committed = false
  try {
    value = await write()
  } catch (error) {
    if (!isCommitted(error)) throw error
    committed = true
  }
  advance?.()
  const result = await refreshSnapshots(client, [...routeCatalogKeys, ...keys])
  return { value, committed, warning: result === 'stale' ? 'stale' : committed ? 'committed' : undefined }
}

export const routeListWriteKey = ['route-list-write'] as const

/** 失效本身不会取消未挂载的请求；先取消再标记，防止迟到的响应清除失效状态。 */
export async function discardRouteSnapshot(client: QueryClient, id: string) {
  const queryKey = ['models', id]
  await client.cancelQueries({ queryKey })
  await client.invalidateQueries({ queryKey, refetchType: 'none' })
}

/** 即时映射已提交，回读失败也不能让旧详情或列表继续作为可写快照。 */
export async function rereadCommittedRoute(client: QueryClient, id: string): Promise<Route> {
  await discardRouteSnapshot(client, id)
  void client.invalidateQueries({ queryKey: ['models'], exact: true })
  return admin.models.get(id)
}

export const currencyQueryKey = ['currency'] as const

export function currencyQueryOptions() {
  return { queryKey: currencyQueryKey, queryFn: admin.currency.get, staleTime: 60_000 }
}

export async function proxyBase(): Promise<string> {
  if (!isTauri) return window.location.origin
  return (await apiBase()).slice(0, -'/api/v1'.length)
}

export async function catalogLogoUrl(providerId: string): Promise<string> {
  return `${await apiBase()}/catalog/providers/${encodeURIComponent(providerId)}/logo`
}
