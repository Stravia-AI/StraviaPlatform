<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { resolve } from '$app/paths'
import { afterNavigate, goto, snapshot } from '$app/navigation'
import { page } from '$app/state'
import { untrack } from 'svelte'
import type { MouseEventHandler } from 'svelte/elements'
import { createQuery, skipToken } from '@tanstack/svelte-query'
import BlocksIcon from '@lucide/svelte/icons/blocks'
import ClipboardCopyIcon from '@lucide/svelte/icons/clipboard-copy'
import CheckIcon from '@lucide/svelte/icons/check'
import Code2Icon from '@lucide/svelte/icons/code-2'
import TerminalSquareIcon from '@lucide/svelte/icons/terminal-square'
import { toast } from 'svelte-sonner'

import { admin, capabilitiesQueryOptions, isTauri, proxyBase } from '#lib/admin-client.js'
import { adminPath } from '#lib/admin-workspace.js'
import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import { capabilityStatus } from '#lib/capability-status.js'
import { getConnectSetup } from '#lib/connect-setup.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
import { applyConnectClient, asConnectClientApplyError, planConnectClient } from '#lib/connect-client-apply.js'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import { logicalModelOption, sortLogicalModels } from '#lib/logical-model.js'
import { syncQueryParams } from '#lib/url-query-nav.js'
import { parseEnumParam } from '#lib/url-query-state.js'
import {
  apiKeyExpiryTime,
  apiKeyReadOnlyReason,
  buildCode,
  clampImageCount,
  CLI_TOOLS,
  cliToolSupportsModel,
  cliToolSupportsWebSearchNotice,
  DEFAULT_CODE_IMAGE_OPTIONS,
  defineClientModel,
  eligibleConnectKeys,
  isExtensionClient,
  isImageCodeProtocol,
  maskApiKey,
  projectAllowsModel,
  projectReadOnlyReason,
  type ClaudeModelMappings,
  type CliToolId,
  type CodeImageOptions,
  type CodeLanguage,
  type CodeProtocol,
  type ConnectClientApplyRequest,
  type GeminiImageAspectRatio,
  type GeminiImageMode,
  type GeminiImageSize,
  type OmpSettings,
  type OpenAiImageBackground,
  type OpenAiImageResponseFormat,
  type OpenAiImageSize,
} from '#lib/connect.js'
import ConnectClientNotices from '#lib/components/connect-client-notices.svelte'
import ConnectControlRow from '#lib/components/connect-control-row.svelte'
import ConnectHarnessInstall from '#lib/components/connect-harness-install.svelte'
import ConnectOmpOptions from '#lib/components/connect-omp-options.svelte'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'

const CONNECT_TABS = ['cli', 'code', 'mcp'] as const
type ConnectTab = (typeof CONNECT_TABS)[number]

interface ConnectSnapshot {
  codeLanguage: CodeLanguage
  codeProtocol: CodeProtocol
  codeModelId: string
  codeKeyId: string
  codeImageOptions: CodeImageOptions
  cliToolId: CliToolId
  cliKeyId: string
  claudeModelIds: Record<keyof ClaudeModelMappings, string>
  mcpKeyId: string
  mcpSnippetFormat: 'json' | 'curl'
}

const emptyKey = 'sk-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'
const setup = getConnectSetup()
const currentProject = getProjectWorkspace()
// The workspace remounts the page on project changes; keep each request tied to that instance.
const projectId = untrack(() => currentProject().id)
const initial = untrack(() => (setup.draft?.projectId === projectId ? setup.draft : undefined))
setup.draft = undefined
setup.createKey = false
const modelsQuery = createQuery(() => ({
  queryKey: ['project-models', projectId],
  queryFn: () => admin.projects.models(projectId),
  staleTime: 0,
  gcTime: 0,
}))
const keysQuery = createQuery(() => ({
  queryKey: ['api-keys', { projectId }],
  queryFn: () => admin.apiKeys.listByProject(projectId),
  staleTime: 0,
  gcTime: 0,
}))
const proxyQuery = createQuery(() => ({
  queryKey: ['proxy-base'],
  queryFn: proxyBase,
  staleTime: Number.POSITIVE_INFINITY,
}))
const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const extensions = ensureBuildExtensionsRegistered()
const hasConnectMcpSlot = $derived(
  extensions.activeSlots(capabilities, 'connect:mcp-endpoints').some((item) => typeof item.component === 'function'),
)
const currentUrl = $derived(page.shallow?.url ?? page.url)
let initialTabOverride = $state<ConnectTab | undefined>(initial?.tab)
let syncedInitialTab = false
let tab = $derived<ConnectTab>(
  initialTabOverride ?? parseEnumParam(currentUrl.searchParams, 'tab', CONNECT_TABS, 'cli'),
)
let codeLanguage = $state<CodeLanguage>(initial?.codeLanguage ?? 'python')
let codeProtocol = $state<CodeProtocol>(initial?.codeProtocol ?? 'openai-compatible')
let codeModelId = $state(initial?.codeModelId ?? '')
let codeKeyId = $state(initial?.codeKeyId ?? '')
let codeImageOptions = $state<CodeImageOptions>({ ...DEFAULT_CODE_IMAGE_OPTIONS, ...initial?.codeImageOptions })
let cliToolId = $state<CliToolId>(initial?.cliToolId ?? 'codex-cli')
let cliKeyId = $state(initial?.cliKeyId ?? '')
let mcpKeyId = $state(initial?.mcpKeyId ?? '')
let mcpSnippetFormat = $state<'json' | 'curl'>(initial?.mcpSnippetFormat ?? 'json')
let applyingClient = $state(false)
let applyFailure = $state.raw<{ input: ConnectClientApplyRequest; message: string; path?: string }>()
let ompSelection = $state(0)
let updateExtensionOnly = $state(false)
let claudeModelIds = $state<Record<keyof ClaudeModelMappings, string>>(
  initial?.claudeModelIds ?? { defaultModel: '', haikuModel: '', sonnetModel: '', opusModel: '' },
)

afterNavigate(() => {
  if (syncedInitialTab || !initialTabOverride) return
  syncedInitialTab = true
  const target = initialTabOverride
  void syncQueryParams({ tab: target }, { defaults: { tab: 'cli' }, shallow: false }).finally(() => {
    const syncedUrl = page.shallow?.url ?? page.url
    if (
      initialTabOverride === target &&
      (syncedUrl.searchParams.get('tab') === target ||
        (target === 'cli' && parseEnumParam(syncedUrl.searchParams, 'tab', CONNECT_TABS, 'cli') === 'cli'))
    ) {
      initialTabOverride = undefined
    }
  })
})

function selectTab(next: string): void {
  if (!(CONNECT_TABS as readonly string[]).includes(next)) return
  const target = next as ConnectTab
  syncedInitialTab = true
  initialTabOverride = undefined
  tab = target
  void syncQueryParams({ tab: target }, { defaults: { tab: 'cli' }, shallow: false })
}

snapshot<ConnectSnapshot>({
  id: 'connect:' + projectId,
  capture: () => ({
    codeLanguage,
    codeProtocol,
    codeModelId,
    codeKeyId,
    codeImageOptions: { ...codeImageOptions },
    cliToolId,
    cliKeyId,
    claudeModelIds: { ...claudeModelIds },
    mcpKeyId,
    mcpSnippetFormat,
  }),
  restore: (value) => {
    if (initial) return
    codeLanguage = value.codeLanguage
    codeProtocol = value.codeProtocol
    codeModelId = value.codeModelId
    codeKeyId = value.codeKeyId
    codeImageOptions = { ...DEFAULT_CODE_IMAGE_OPTIONS, ...value.codeImageOptions }
    cliToolId = value.cliToolId
    cliKeyId = value.cliKeyId
    claudeModelIds = { ...value.claudeModelIds }
    mcpKeyId = value.mcpKeyId
    mcpSnippetFormat = value.mcpSnippetFormat
  },
})

const models = $derived(
  sortLogicalModels(
    (modelsQuery.data ?? []).filter(
      (model) =>
        model.is_enabled &&
        projectAllowsModel(currentProject(), model.id) &&
        (model.purpose === 'inference' || model.purpose === 'image_generation'),
    ),
  ),
)
const codeIsImage = $derived(isImageCodeProtocol(codeProtocol))
const codeModels = $derived(
  models.filter((model) => (codeIsImage ? model.purpose === 'image_generation' : model.purpose === 'inference')),
)
const apiKeys = $derived(keysQuery.data ?? [])
const usesExtension = $derived(isExtensionClient(cliToolId))
const supportsCompaction = $derived(cliToolId === 'omp' || cliToolId === 'pi' || cliToolId === 'deepseek-harness')
let now = $state(Date.now())
const activeKeys = $derived(
  projectReadOnlyReason(currentProject(), now)
    ? []
    : apiKeys.filter((key) => key.project_id === projectId && !apiKeyReadOnlyReason(key, now)),
)
// Expiring credentials must disappear even if the user leaves a preview open.
$effect(() => {
  if (!activeKeys.length) return
  let expiry = apiKeyExpiryTime(currentProject().expires_at)
  for (const key of activeKeys) expiry = Math.min(expiry, apiKeyExpiryTime(key.expires_at))
  if (!Number.isFinite(expiry)) return
  const timer = window.setTimeout(
    () => {
      now = Date.now()
    },
    Math.min(Math.max(0, expiry - Date.now()), 2_147_483_647),
  )
  return () => window.clearTimeout(timer)
})
const cliModels = $derived(models.filter((model) => cliToolSupportsModel(cliToolId, model.purpose)))
const cliKeys = $derived(eligibleConnectKeys(activeKeys, usesExtension ? undefined : cliModels, [currentProject()]))
const host = $derived(proxyQuery.data ?? window.location.origin)
// A cached key or model may have moved out of this project since the last visit.
const resourcesPending = $derived.by(() => {
  // 逐项订阅状态。概览已缓存相同数据时，先返回的查询可能只有加载状态发生变化。
  const modelsReady = modelsQuery.isFetchedAfterMount
  const keysReady = keysQuery.isFetchedAfterMount
  const proxyPending = proxyQuery.isPending
  return !modelsReady || !keysReady || proxyPending
})
const blockingResourceError = $derived(modelsQuery.error ?? keysQuery.error ?? proxyQuery.error)
const codeModel = $derived(codeModels.find((model) => model.id === codeModelId))
const codeKeys = $derived(codeModel ? eligibleConnectKeys(activeKeys, [codeModel], [currentProject()]) : [])
const selectedCodeKey = $derived(
  codeKeys.find((key) => key.id === codeKeyId) ?? (codeKeys.length === 1 ? codeKeys[0] : undefined),
)
const selectedCliKey = $derived(
  cliKeys.find((key) => key.id === cliKeyId) ?? (cliKeys.length === 1 ? cliKeys[0] : undefined),
)
const selectedTool = $derived(CLI_TOOLS.find((tool) => tool.id === cliToolId) ?? CLI_TOOLS[0])
const extensionName = $derived(cliToolId === 'omp' ? 'omp' : selectedTool.name)
const needsWebSearchConfig = $derived(cliToolSupportsWebSearchNotice(cliToolId))
const webSearchQuery = createQuery(() => ({
  queryKey: ['project-effective-config', projectId],
  queryFn: () => admin.projects.effectiveConfig(projectId),
  staleTime: 0,
  enabled: needsWebSearchConfig,
}))
const webSearchStatus = $derived(capabilityStatus(webSearchQuery, (config) => config.web_search.effective.enabled))
const codeApiKey = $derived(selectedCodeKey?.key ?? emptyKey)
// Cache keys identify the credential revision, never the secret. A late response belongs only to its own selection.
const ompKey = $derived(usesExtension && !resourcesPending && !blockingResourceError ? selectedCliKey : undefined)
const ompUpgrade = $derived(isTauri && usesExtension && updateExtensionOnly)
const ompQuery = createQuery(() => {
  const key = ompKey
  return {
    queryKey: ['connect-omp-options', cliToolId, host, key?.id, key?.project_id, key?.updated_at, ompSelection],
    queryFn: key ? admin.connectClients.ompOptions.bind(null, key.key) : skipToken,
    enabled: !!key && !ompUpgrade,
    retry: false,
    gcTime: 0,
  }
})
const ompOptions = $derived(ompKey && ompQuery.isSuccess ? ompQuery.data : undefined)
let ompSettings = $derived.by((): OmpSettings | undefined => {
  if (!ompKey || !ompOptions) return undefined
  const saved =
    ompSelection === 0 && initial?.cliToolId === cliToolId && initial.cliKeyId === ompKey.id
      ? initial.ompSettings
      : undefined
  if (!saved) return { webSearch: false, imageGeneration: false }
  return {
    webSearch: saved.webSearch && ompOptions.webSearch === 'available',
    imageGeneration: saved.imageGeneration && ompOptions.imageGeneration === 'available',
    compactionModel: supportsCompaction
      ? ompOptions.models.find((model) => model.modelId === saved.compactionModel)?.modelId
      : undefined,
  }
})
const clientConfigModels = $derived(cliModels.map(defineClientModel))
const claudeMappings = $derived.by((): ClaudeModelMappings | undefined => {
  const mappings = {
    defaultModel: cliModels.find((model) => model.id === claudeModelIds.defaultModel)?.model_id,
    haikuModel: cliModels.find((model) => model.id === claudeModelIds.haikuModel)?.model_id,
    sonnetModel: cliModels.find((model) => model.id === claudeModelIds.sonnetModel)?.model_id,
    opusModel: cliModels.find((model) => model.id === claudeModelIds.opusModel)?.model_id,
  }
  if (!mappings.defaultModel || !mappings.haikuModel || !mappings.sonnetModel || !mappings.opusModel) return undefined
  return mappings as ClaudeModelMappings
})
const connectClientInput = $derived.by((): ConnectClientApplyRequest | undefined => {
  if (resourcesPending || blockingResourceError || !selectedCliKey) return undefined
  if (isExtensionClient(cliToolId)) {
    if (ompUpgrade) return { tool: cliToolId, host, apiKey: selectedCliKey.key, models: [] }
    if (!ompOptions || !ompSettings) return undefined
    if (!ompOptions.models.length && !ompSettings.webSearch && !ompSettings.imageGeneration) return undefined
    return { tool: cliToolId, host, apiKey: selectedCliKey.key, models: ompOptions.models, omp: ompSettings }
  }
  if (clientConfigModels.length === 0) return undefined
  if (cliToolId === 'claude-code') {
    if (!claudeMappings) return undefined
    return { tool: cliToolId, host, apiKey: selectedCliKey.key, models: clientConfigModels, mappings: claudeMappings }
  }
  return {
    tool: cliToolId,
    host,
    apiKey: selectedCliKey.key,
    models: clientConfigModels,
    transparentImageInputEnabled: selectedCliKey.transparent_injection_enabled,
  }
})
const connectPlanQuery = createQuery(() => {
  const input = connectClientInput
  return {
    queryKey: [
      'connect-client-plan',
      cliToolId,
      selectedCliKey?.id,
      projectId,
      selectedCliKey?.updated_at,
      usesExtension ? ompSelection : undefined,
      host,
      input?.models,
      input && 'omp' in input ? input.omp : claudeMappings,
      selectedCliKey?.transparent_injection_enabled,
    ],
    queryFn: input ? planConnectClient.bind(null, input) : skipToken,
    gcTime: 0,
    retry: false,
  }
})
const connectPlan = $derived(connectClientInput && connectPlanQuery.isSuccess ? connectPlanQuery.data : undefined)
const generatedCode = $derived(
  buildCode({
    protocol: codeProtocol,
    model: codeModel?.model_id ?? (codeIsImage ? 'image-model' : 'gpt-4o'),
    apiKey: codeApiKey,
    host,
    language: codeLanguage,
    imageOptions: codeImageOptions,
  }),
)
const generatedCliConfig = $derived(connectPlan?.preview ?? '')

const selectedMcpKey = $derived(
  activeKeys.find((key) => key.id === mcpKeyId) ?? (activeKeys.length === 1 ? activeKeys[0] : undefined),
)
const builtinMcpUrl = $derived(`${host.replace(/\/+$/, '')}/mcp`)
const generatedMcpSnippet = $derived.by(() => {
  const token = selectedMcpKey?.key || '<YOUR_STRAVIA_API_KEY>'
  if (mcpSnippetFormat === 'json') {
    return JSON.stringify(
      { mcpServers: { stravia: { url: builtinMcpUrl, headers: { Authorization: `Bearer ${token}` } } } },
      null,
      2,
    )
  }
  const payload = JSON.stringify({
    jsonrpc: '2.0',
    id: 1,
    method: 'initialize',
    params: {
      protocolVersion: '2025-03-26',
      capabilities: {},
      clientInfo: { name: 'stravia-curl-check', version: '1.0' },
    },
  })
  return [
    `curl -sS -X POST '${builtinMcpUrl.replaceAll("'", "'\\''")}' \\`,
    `  -H 'Content-Type: application/json' \\`,
    `  -H 'Accept: application/json, text/event-stream' \\`,
    `  -H 'Authorization: Bearer ${token.replaceAll("'", "'\\''")}' \\`,
    `  -d '${payload.replaceAll("'", "'\\''")}'`,
  ].join('\n')
})

const chatCodeProtocols = [
  { id: 'openai-compatible' as const, name: () => 'OpenAI Compatible', path: () => '/v1/chat/completions' },
  { id: 'open-responses' as const, name: () => 'Open Responses', path: () => '/v1/responses' },
  { id: 'anthropic-messages' as const, name: () => 'Anthropic Messages', path: () => '/v1/messages' },
  { id: 'google-gemini' as const, name: () => 'Google Gemini', path: () => '/v1beta/models/{model}:generateContent' },
] as const

const imageCodeProtocols = [
  {
    id: 'openai-images-generations' as const,
    name: () => m.connect_protocol_openai_images_generations(),
    path: () => '/v1/images/generations',
  },
  {
    id: 'openai-images-edits' as const,
    name: () => m.connect_protocol_openai_images_edits(),
    path: () => '/v1/images/edits',
  },
  {
    id: 'google-gemini-image' as const,
    name: () => m.connect_protocol_google_gemini_image(),
    path: () =>
      codeImageOptions.geminiStream
        ? '/v1beta/models/{model}:streamGenerateContent?alt=sse'
        : '/v1beta/models/{model}:generateContent',
  },
] as const

const allCodeProtocols = [...chatCodeProtocols, ...imageCodeProtocols] as const
const selectedCodeProtocolInfo = $derived(
  allCodeProtocols.find((protocol) => protocol.id === codeProtocol) ?? chatCodeProtocols[0],
)

const openAiImageSizes: readonly { value: OpenAiImageSize; label: () => string }[] = [
  { value: 'auto', label: () => m.connect_image_size_auto() },
  { value: '1024x1024', label: () => '1024x1024 (1:1 · 1K)' },
  { value: '1024x1536', label: () => '1024x1536 (2:3 · 1K)' },
  { value: '1536x1024', label: () => '1536x1024 (3:2 · 1K)' },
  { value: '1792x1024', label: () => '1792x1024 (16:9 · 1K)' },
  { value: '1024x1792', label: () => '1024x1792 (9:16 · 1K)' },
  { value: '2048x2048', label: () => '2048x2048 (1:1 · 2K)' },
  { value: '4096x4096', label: () => '4096x4096 (1:1 · 4K)' },
]

const openAiImageBackgrounds: readonly { value: OpenAiImageBackground; label: () => string }[] = [
  { value: 'auto', label: () => m.connect_image_background_auto() },
  { value: 'opaque', label: () => m.connect_image_background_opaque() },
  { value: 'transparent', label: () => m.connect_image_background_transparent() },
]

const openAiResponseFormats: readonly { value: OpenAiImageResponseFormat; label: () => string }[] = [
  { value: 'b64_json', label: () => m.connect_image_response_format_b64() },
  { value: 'url', label: () => m.connect_image_response_format_url() },
]

const geminiImageModes: readonly { value: GeminiImageMode; label: () => string }[] = [
  { value: 'text-to-image', label: () => m.connect_gemini_image_mode_t2i() },
  { value: 'image-to-image', label: () => m.connect_gemini_image_mode_i2i() },
]

const geminiAspectRatios: readonly GeminiImageAspectRatio[] = ['1:1', '2:3', '3:2', '3:4', '4:3', '9:16', '16:9']
const geminiImageSizes: readonly GeminiImageSize[] = ['1K', '2K', '4K']

const claudeMappingRows = [
  { id: 'cli-default-model', key: 'defaultModel', label: () => m.connect_default_model() },
  { id: 'cli-haiku-model', key: 'haikuModel', label: () => m.connect_haiku_model_mapping() },
  { id: 'cli-sonnet-model', key: 'sonnetModel', label: () => m.connect_sonnet_model_mapping() },
  { id: 'cli-opus-model', key: 'opusModel', label: () => m.connect_opus_model_mapping() },
] as const

const copyGeneratedCliConfig: MouseEventHandler<HTMLElement> = ({ currentTarget }) =>
  void copyOutput(generatedCliConfig, currentTarget)
const copyGeneratedCode: MouseEventHandler<HTMLElement> = ({ currentTarget }) =>
  void copyOutput(generatedCode, currentTarget)
const copyGeneratedMcpSnippet: MouseEventHandler<HTMLElement> = ({ currentTarget }) =>
  void copyOutput(generatedMcpSnippet, currentTarget)

async function copyOutput(value: string, trigger: HTMLElement): Promise<void> {
  try {
    await copyText(value, trigger)
    toast.success(m.common_copied_clipboard())
  } catch {
    toast.error(m.common_not_copy_clipboard())
  }
}

async function applySelectedClient(): Promise<void> {
  if (!isTauri || !connectClientInput || !connectPlan || applyingClient) return
  const input = connectClientInput
  const client = selectedTool.name
  applyingClient = true
  applyFailure = undefined
  try {
    await applyConnectClient(input)
    toast.success(
      isExtensionClient(input.tool) && !('omp' in input)
        ? m.connect_omp_upgrade_done({ client: extensionName })
        : m.connect_apply_success_restart({ client }),
    )
    if (input === connectClientInput) await connectPlanQuery.refetch()
  } catch (error) {
    const applyError = asConnectClientApplyError(error)
    if (isExtensionClient(input.tool)) applyFailure = { input, ...applyError }
    else toast.error(m.connect_apply_failed({ message: applyError.message }), { description: applyError.path })
  } finally {
    applyingClient = false
  }
}

function retryResources(): void {
  void Promise.all([modelsQuery.refetch(), keysQuery.refetch(), proxyQuery.refetch()])
}

function saveConnectDraft(createKey = false): void {
  setup.draft = {
    projectId,
    tab,
    codeLanguage,
    codeProtocol,
    codeModelId: codeModel?.id ?? '',
    codeKeyId: selectedCodeKey?.id ?? '',
    codeImageOptions: { ...codeImageOptions },
    cliToolId,
    cliKeyId: selectedCliKey?.id ?? '',
    ompSettings: ompSettings && { ...ompSettings },
    claudeModelIds: { ...claudeModelIds },
    mcpKeyId: selectedMcpKey?.id ?? '',
    mcpSnippetFormat,
  }
  setup.createKey = createKey
}

function manageResource(path: '/models' | '/api-keys', createKey = false): void {
  saveConnectDraft(createKey)
  void goto(resolve(path === '/models' ? adminPath('models') : projectPath(projectId, 'api-keys')))
}
</script>

<svelte:head><title>{m.connect_connect_apps()} · Stravia</title></svelte:head>

{#snippet keyHeaderActions()}
  {#if apiKeys.length > 0}
    <button
      type="button"
      aria-label={m.connect_manage_api_keys()}
      class="font-medium text-primary underline-offset-2 hover:underline"
      onclick={() => manageResource('/api-keys')}>
      {m.connect_key_manage_short()}
    </button>
    <span class="text-border" aria-hidden="true">·</span>
  {/if}
  <button
    type="button"
    aria-label={m.connect_create_an_api_key()}
    class="font-medium text-primary underline-offset-2 hover:underline"
    onclick={() => manageResource('/api-keys', true)}>
    {m.connect_key_create_short()}
  </button>
{/snippet}

{#snippet emptyKeyActions()}
  <div class="flex flex-wrap gap-2">
    <Button variant="outline" size="sm" onclick={() => manageResource('/api-keys', true)}>
      {m.connect_create_an_api_key()}
    </Button>
    {#if apiKeys.length > 0}
      <Button variant="ghost" size="sm" onclick={() => manageResource('/api-keys')}>
        {m.connect_manage_api_keys()}
      </Button>
    {/if}
  </div>
{/snippet}

<div class="@container/connect">
  <div class="route-page connect-page">
    <PageHeader title={m.connect_connect_apps()} />

    {#if resourcesPending}
      <div class="grid w-full max-w-72 grid-cols-2 gap-1" aria-label={m.connect_loading_output_modes()}>
        <Skeleton class="h-10" /><Skeleton class="h-10" />
      </div>
      <div class="grid gap-6 @min-[68rem]/connect:grid-cols-[minmax(20rem,24rem)_minmax(0,1fr)]">
        <Skeleton class="h-96" />
        <Skeleton class="h-96" />
      </div>
    {:else if blockingResourceError}
      <RequestFailure
        title={m.connect_connection_setup_unavailable()}
        message={localizeBackendErrorMessage(blockingResourceError)}
        retry={retryResources}
        retrying={modelsQuery.isFetching || keysQuery.isFetching || proxyQuery.isFetching} />
    {:else}
      <Tabs.Root bind:value={() => tab, selectTab} class="min-h-0 flex-1">
        <Tabs.List class="shrink-0" aria-label={m.connect_setup_format()}>
          <Tabs.Trigger value="cli">
            <TerminalSquareIcon data-icon="inline-start" />{m.connect_clients_label()}
          </Tabs.Trigger>
          <Tabs.Trigger value="code"><Code2Icon data-icon="inline-start" />{m.connect_code()}</Tabs.Trigger>
          <Tabs.Trigger value="mcp"><BlocksIcon data-icon="inline-start" />{m.connect_mcp_tab()}</Tabs.Trigger>
        </Tabs.List>

        <Tabs.Content value="cli" class="mt-5 min-h-0 data-active:flex data-active:flex-col">
          <div
            class="grid grid-cols-1 gap-6 @min-[68rem]/connect:min-h-0 @min-[68rem]/connect:flex-1 @min-[68rem]/connect:grid-cols-[minmax(20rem,24rem)_minmax(0,1fr)] @min-[68rem]/connect:grid-rows-[minmax(0,1fr)]">
            <section
              class="contents min-w-0 @min-[68rem]/connect:block @min-[68rem]/connect:min-h-0 @min-[68rem]/connect:space-y-5 @min-[68rem]/connect:overflow-y-auto"
              aria-labelledby="cli-controls-title">
              <h2 id="cli-controls-title" class="sr-only">{m.connect_client_setup()}</h2>
              <SettingsSection id="connect-cli-base" title={m.connect_section_base()}>
                <ConnectControlRow label={m.connect_client()} labelFor="cli-tool" hint={selectedTool.description()}>
                  <Select.Root
                    type="single"
                    bind:value={
                      () => cliToolId,
                      (tool: CliToolId) => {
                        if (tool !== cliToolId) {
                          ompSelection++
                          updateExtensionOnly = false
                          cliToolId = tool
                        }
                      }
                    }
                    disabled={applyingClient}>
                    <Select.Trigger id="cli-tool" class="w-full min-w-0">
                      <span class="truncate">{selectedTool.name}</span>
                    </Select.Trigger>
                    <Select.Content>
                      <Select.Group>
                        {#each CLI_TOOLS as tool (tool.id)}<Select.Item value={tool.id} label={tool.name}>
                            {tool.name}
                          </Select.Item>{/each}
                      </Select.Group>
                    </Select.Content>
                  </Select.Root>
                </ConnectControlRow>
                <ConnectControlRow
                  label={m.common_api_key()}
                  labelFor="cli-key"
                  hint={usesExtension
                    ? undefined
                    : cliToolId === 'claude-code'
                      ? m.connect_model_mapping_scope()
                      : m.connect_all_api_key_models_included()}>
                  {#snippet headerAction()}
                    {#if selectedCliKey}
                      {@render keyHeaderActions()}
                    {/if}
                  {/snippet}
                  <Select.Root
                    type="single"
                    bind:value={
                      () => selectedCliKey?.id ?? '',
                      (value: string) => {
                        // A → B → A must not reattach to the first Key’s outstanding discovery or preview.
                        if (value !== selectedCliKey?.id) ompSelection++
                        cliKeyId = value
                      }
                    }
                    disabled={cliKeys.length === 0 || applyingClient}>
                    <Select.Trigger id="cli-key" class="w-full min-w-0">
                      <span class="truncate">
                        {selectedCliKey
                          ? `${selectedCliKey.name} · ${maskApiKey(selectedCliKey.key)}`
                          : m.connect_select_api_key()}
                      </span>
                    </Select.Trigger>
                    <Select.Content>
                      <Select.Group>
                        {#each cliKeys as key (key.id)}<Select.Item value={key.id} label={key.name}>
                            {key.name} · {maskApiKey(key.key)}
                          </Select.Item>{/each}
                      </Select.Group>
                    </Select.Content>
                  </Select.Root>
                  {#snippet below()}
                    {#if !selectedCliKey}
                      {@render emptyKeyActions()}
                    {/if}
                  {/snippet}
                </ConnectControlRow>
              </SettingsSection>

              {#if ompKey && (isTauri || (!ompUpgrade && ompOptions && ompSettings))}
                {#key ompKey.id}
                  <ConnectOmpOptions
                    client={extensionName}
                    {supportsCompaction}
                    options={ompOptions}
                    settings={ompSettings}
                    projectId={ompKey.project_id}
                    disabled={applyingClient}
                    showUpgradeToggle={isTauri}
                    upgradeOnly={ompUpgrade}
                    onUpgradeChange={(checked: boolean) => {
                      updateExtensionOnly = checked
                    }}
                    onChange={(settings: OmpSettings) => (ompSettings = settings)}
                    onNavigate={() => saveConnectDraft(false)} />
                {/key}
              {:else if selectedCliKey && cliModels.length > 0 && cliToolId === 'claude-code'}
                <SettingsSection id="connect-claude-mappings" title={m.connect_section_claude_mappings()}>
                  {#each claudeMappingRows as row (row.id)}
                    <ConnectControlRow label={row.label()} labelFor={row.id}>
                      <SearchCombobox
                        id={row.id}
                        value={claudeModelIds[row.key]}
                        options={cliModels.map(logicalModelOption)}
                        placeholder={m.common_select_model()}
                        emptyText={m.common_no_matching_models()}
                        onValueChange={(value: string) => (claudeModelIds[row.key] = value)} />
                    </ConnectControlRow>
                  {/each}
                </SettingsSection>
              {/if}

              <ConnectClientNotices
                toolId={cliToolId}
                toolName={selectedTool.name}
                {host}
                {webSearchStatus}
                onNavigate={() => saveConnectDraft(false)} />
            </section>

            <section
              class={['flex min-h-0 min-w-0 flex-col', usesExtension && 'overflow-y-auto']}
              aria-labelledby="cli-output-title">
              {#if usesExtension && connectPlan}
                <h2 id="cli-output-title" class="sr-only">
                  {m.providers_connection_check_stage_configuration()}
                </h2>
                {@const failure = applyFailure}
                {#if failure && failure.input === connectClientInput}
                  <RequestFailure
                    class="mb-4"
                    message={ompUpgrade
                      ? m.connect_omp_upgrade_failed({ client: extensionName, message: failure.message })
                      : m.connect_apply_failed({ message: failure.message })}>
                    {#if failure.path}<p class="font-technical break-all">{failure.path}</p>{/if}
                  </RequestFailure>
                {/if}
                {#key connectPlan}
                  <ConnectHarnessInstall
                    clientName={extensionName}
                    clientVersion={cliToolId === 'omp' ? 'omp v19.5.1' : undefined}
                    plan={connectPlan}
                    upgradeOnly={ompUpgrade}
                    applying={applyingClient}
                    installSummary={cliToolId === 'omp'
                      ? m.connect_omp_install_summary()
                      : cliToolId === 'openclaw'
                        ? m.connect_openclaw_install_summary()
                        : m.connect_harness_install_summary({ client: extensionName })}
                    migrationTitle={cliToolId === 'omp' ? m.connect_omp_migration_title() : undefined}
                    migrationItems={cliToolId === 'omp'
                      ? [m.connect_omp_migration_models(), m.connect_omp_migration_upgrade()]
                      : undefined}
                    desktopDescription={ompUpgrade
                      ? cliToolId === 'opencode' || cliToolId === 'hermes-agent'
                        ? m.connect_harness_upgrade_description({ client: extensionName })
                        : m.connect_omp_upgrade_description({ client: extensionName })
                      : m.connect_omp_desktop({ client: extensionName })}
                    confirmTitle={ompUpgrade
                      ? m.connect_omp_upgrade_confirm({ client: extensionName })
                      : m.connect_omp_confirm({ client: extensionName })}
                    applyLabel={ompUpgrade ? m.connect_omp_upgrade() : m.connect_apply()}
                    confirmApplyLabel={ompUpgrade ? m.connect_omp_upgrade() : m.connect_omp_apply()}
                    onApply={applySelectedClient}
                    onCopy={copyOutput} />
                {/key}
              {:else}
                <div class="mb-3.5 flex shrink-0 flex-wrap items-start justify-between gap-4">
                  <h2 id="cli-output-title" class="route-section-title font-structural">
                    {m.providers_connection_check_stage_configuration()}
                  </h2>
                  <div class="flex flex-wrap gap-2">
                    {#if isTauri && !usesExtension}
                      <Button onclick={() => void applySelectedClient()} disabled={!connectPlan || applyingClient}>
                        {#if applyingClient}<Spinner data-icon="inline-start" />{:else}<CheckIcon
                            data-icon="inline-start" />{/if}{applyingClient ? m.connect_applying() : m.connect_apply()}
                      </Button>
                    {/if}
                    {#if !usesExtension}
                      <Button
                        variant={isTauri ? 'outline' : 'default'}
                        onclick={copyGeneratedCliConfig}
                        disabled={!generatedCliConfig}>
                        <ClipboardCopyIcon data-icon="inline-start" />{m.connect_copy_configuration()}
                      </Button>
                    {/if}
                  </div>
                </div>
                {#if !ompUpgrade && ompKey && ompQuery.isError}
                  <RequestFailure
                    title={m.connect_omp_failed()}
                    message={localizeBackendErrorMessage(ompQuery.error)}
                    retry={() => ompQuery.refetch()}
                    retrying={ompQuery.isFetching} />
                {:else if connectClientInput && connectPlanQuery.isError}
                  {@const planError = asConnectClientApplyError(connectPlanQuery.error)}
                  <RequestFailure
                    class="mb-3 shrink-0"
                    title={ompUpgrade ? m.connect_omp_upgrade_plan_failed() : m.connect_apply_plan_failed()}
                    message={planError.message}
                    retry={() => connectPlanQuery.refetch()}
                    retrying={connectPlanQuery.isFetching}>
                    {#if planError.path}<p class="font-technical break-all">{planError.path}</p>{/if}
                  </RequestFailure>
                {:else if generatedCliConfig}
                  <pre class="route-code-plane min-h-96 flex-1">{generatedCliConfig}</pre>
                {:else}
                  <Empty.Root class="min-h-72 border-y">
                    <Empty.Header>
                      {#if !usesExtension && cliModels.length === 0}
                        <Empty.Title>{m.connect_add_model_first()}</Empty.Title>
                        <Empty.Description>
                          {m.connect_connect_model_service_add_model_generating_code()}
                        </Empty.Description>
                      {:else if cliKeys.length === 0}
                        <Empty.Title>{m.connect_no_eligible_key()}</Empty.Title>
                        <Empty.Description>
                          {usesExtension
                            ? m.connect_omp_no_key()
                            : apiKeys.length
                              ? m.connect_no_eligible_key_description()
                              : m.connect_create_key_description()}
                        </Empty.Description>
                      {:else if !selectedCliKey}
                        <Empty.Title>{m.connect_select_api_key()}</Empty.Title>
                        <Empty.Description>{m.connect_select_api_key_client_description()}</Empty.Description>
                      {:else if usesExtension && !ompUpgrade && !ompOptions}
                        <Empty.Title>{m.connect_omp_loading()}</Empty.Title>
                      {:else if ompOptions && !connectClientInput}
                        {#if ompOptions.webSearch === 'available' || ompOptions.imageGeneration === 'available'}
                          <Empty.Title>{m.connect_omp_choose_tool()}</Empty.Title>
                          <Empty.Description>{m.connect_omp_choose_tool_hint()}</Empty.Description>
                        {:else}
                          <Empty.Title>{m.connect_omp_empty()}</Empty.Title>
                          <Empty.Description>{m.connect_omp_empty_hint()}</Empty.Description>
                        {/if}
                      {:else if cliToolId === 'claude-code' && !claudeMappings}
                        <Empty.Title>{m.connect_complete_model_mappings()}</Empty.Title>
                        <Empty.Description>{m.connect_complete_model_mappings_description()}</Empty.Description>
                      {:else}
                        <Empty.Title>{m.connect_loading_global_config()}</Empty.Title>
                      {/if}
                    </Empty.Header>{#if !usesExtension && cliModels.length === 0}<Empty.Content>
                        <Button onclick={() => manageResource('/models')}>{m.connect_go_models()}</Button>
                      </Empty.Content>{/if}
                  </Empty.Root>
                {/if}
              {/if}
            </section>
          </div>
        </Tabs.Content>

        <Tabs.Content value="code" class="mt-5 min-h-0 data-active:flex data-active:flex-col">
          <div
            class="grid gap-6 @min-[68rem]/connect:min-h-0 @min-[68rem]/connect:flex-1 @min-[68rem]/connect:grid-cols-[minmax(20rem,24rem)_minmax(0,1fr)] @min-[68rem]/connect:grid-rows-[minmax(0,1fr)]">
            <section
              class="min-w-0 space-y-5 @min-[68rem]/connect:min-h-0 @min-[68rem]/connect:overflow-y-auto"
              aria-labelledby="code-controls-title">
              <h2 id="code-controls-title" class="sr-only">{m.connect_api_example_setup()}</h2>
              <SettingsSection id="connect-code-base" title={m.connect_section_base()}>
                <ConnectControlRow
                  label={m.connect_api_format()}
                  labelFor="code-protocol"
                  hint={selectedCodeProtocolInfo.path()}>
                  <Select.Root type="single" bind:value={codeProtocol}>
                    <Select.Trigger id="code-protocol" class="w-full min-w-0">
                      <span class="truncate">
                        {selectedCodeProtocolInfo.name()}
                      </span>
                    </Select.Trigger>
                    <Select.Content>
                      <Select.Group>
                        <Select.GroupHeading>{m.connect_protocol_group_chat()}</Select.GroupHeading>
                        {#each chatCodeProtocols as protocol (protocol.id)}<Select.Item
                            value={protocol.id}
                            label={protocol.name()}>
                            {protocol.name()}
                          </Select.Item>{/each}
                      </Select.Group>
                      <Select.Separator />
                      <Select.Group>
                        <Select.GroupHeading>{m.connect_protocol_group_image()}</Select.GroupHeading>
                        {#each imageCodeProtocols as protocol (protocol.id)}<Select.Item
                            value={protocol.id}
                            label={protocol.name()}>
                            {protocol.name()}
                          </Select.Item>{/each}
                      </Select.Group>
                    </Select.Content>
                  </Select.Root>
                </ConnectControlRow>
                <ConnectControlRow label={m.common_model()} labelFor="code-model">
                  <SearchCombobox
                    id="code-model"
                    value={codeModel?.id ?? ''}
                    options={codeModels.map(logicalModelOption)}
                    placeholder={codeModels.length
                      ? m.common_select_model()
                      : codeIsImage
                        ? m.connect_no_image_models()
                        : m.connect_add_model_first()}
                    emptyText={m.common_no_matching_models()}
                    disabled={codeModels.length === 0}
                    onValueChange={(value: string) => (codeModelId = value)} />
                </ConnectControlRow>
                <ConnectControlRow label={m.common_api_key()} labelFor="code-key">
                  {#snippet headerAction()}
                    {#if selectedCodeKey}
                      {@render keyHeaderActions()}
                    {/if}
                  {/snippet}
                  <Select.Root
                    type="single"
                    bind:value={
                      () => selectedCodeKey?.id ?? '',
                      (value: string) => {
                        codeKeyId = value
                      }
                    }
                    disabled={codeKeys.length === 0}>
                    <Select.Trigger id="code-key" class="w-full min-w-0">
                      <span class="truncate">
                        {selectedCodeKey
                          ? `${selectedCodeKey.name} · ${maskApiKey(selectedCodeKey.key)}`
                          : m.connect_select_api_key()}
                      </span>
                    </Select.Trigger>
                    <Select.Content>
                      <Select.Group>
                        {#each codeKeys as key (key.id)}<Select.Item value={key.id} label={key.name}>
                            {key.name} · {maskApiKey(key.key)}
                          </Select.Item>{/each}
                      </Select.Group>
                    </Select.Content>
                  </Select.Root>
                  {#snippet below()}
                    {#if !codeModel && codeModels.length > 0}
                      <p class="text-xs text-muted-foreground">
                        {m.connect_choose_model_for_key()}
                      </p>
                    {/if}
                    {#if !selectedCodeKey}
                      {@render emptyKeyActions()}
                    {/if}
                  {/snippet}
                </ConnectControlRow>
              </SettingsSection>

              {#if codeProtocol === 'openai-images-generations' || codeProtocol === 'openai-images-edits'}
                <SettingsSection id="connect-code-options" title={m.connect_section_code_options()}>
                  <ConnectControlRow
                    label={m.connect_image_size()}
                    labelFor="code-image-size"
                    hint={codeProtocol === 'openai-images-edits' ? m.connect_image_edits_hint() : undefined}>
                    <Select.Root
                      type="single"
                      bind:value={
                        () => codeImageOptions.size,
                        (value: string) => {
                          codeImageOptions.size = value as OpenAiImageSize
                        }
                      }>
                      <Select.Trigger id="code-image-size" class="w-full min-w-0">
                        <span class="truncate">
                          {openAiImageSizes.find((opt) => opt.value === codeImageOptions.size)?.label() ??
                            codeImageOptions.size}
                        </span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          {#each openAiImageSizes as opt (opt.value)}<Select.Item value={opt.value} label={opt.label()}>
                              {opt.label()}
                            </Select.Item>{/each}
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                  </ConnectControlRow>

                  <ConnectControlRow
                    label={m.connect_image_background()}
                    labelFor="code-image-background"
                    hint={codeImageOptions.background === 'transparent'
                      ? m.connect_image_background_transparent_hint()
                      : undefined}>
                    <Select.Root
                      type="single"
                      bind:value={
                        () => codeImageOptions.background,
                        (value: string) => {
                          codeImageOptions.background = value as OpenAiImageBackground
                        }
                      }>
                      <Select.Trigger id="code-image-background" class="w-full min-w-0">
                        <span class="truncate">
                          {openAiImageBackgrounds.find((opt) => opt.value === codeImageOptions.background)?.label() ??
                            codeImageOptions.background}
                        </span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          {#each openAiImageBackgrounds as opt (opt.value)}<Select.Item
                              value={opt.value}
                              label={opt.label()}>
                              {opt.label()}
                            </Select.Item>{/each}
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                  </ConnectControlRow>

                  <ConnectControlRow
                    label={m.connect_image_response_format()}
                    labelFor="code-image-format"
                    hint={codeImageOptions.responseFormat === 'url'
                      ? m.connect_image_response_format_url_hint()
                      : m.connect_image_response_format_b64_hint()}>
                    <Select.Root
                      type="single"
                      bind:value={
                        () => codeImageOptions.responseFormat,
                        (value: string) => {
                          codeImageOptions.responseFormat = value as OpenAiImageResponseFormat
                        }
                      }>
                      <Select.Trigger id="code-image-format" class="w-full min-w-0">
                        <span class="truncate">
                          {openAiResponseFormats
                            .find((opt) => opt.value === codeImageOptions.responseFormat)
                            ?.label() ?? codeImageOptions.responseFormat}
                        </span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          {#each openAiResponseFormats as opt (opt.value)}<Select.Item
                              value={opt.value}
                              label={opt.label()}>
                              {opt.label()}
                            </Select.Item>{/each}
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                  </ConnectControlRow>

                  <ConnectControlRow
                    label={m.connect_image_count()}
                    labelFor="code-image-n"
                    hint={m.connect_image_count_hint()}>
                    <Input
                      id="code-image-n"
                      type="number"
                      min={1}
                      max={10}
                      step={1}
                      bind:value={
                        () => String(codeImageOptions.n),
                        (value: string) => {
                          const parsed = Number.parseInt(value, 10)
                          if (!Number.isNaN(parsed)) codeImageOptions.n = clampImageCount(parsed)
                        }
                      } />
                  </ConnectControlRow>
                </SettingsSection>
              {:else if codeProtocol === 'google-gemini-image'}
                <SettingsSection id="connect-code-options" title={m.connect_section_code_options()}>
                  <ConnectControlRow
                    label={m.connect_gemini_image_mode()}
                    labelFor="code-gemini-mode"
                    hint={m.connect_gemini_image_mode_hint()}>
                    <Select.Root
                      type="single"
                      bind:value={
                        () => codeImageOptions.geminiMode,
                        (value: string) => {
                          codeImageOptions.geminiMode = value as GeminiImageMode
                        }
                      }>
                      <Select.Trigger id="code-gemini-mode" class="w-full min-w-0">
                        <span class="truncate">
                          {geminiImageModes.find((opt) => opt.value === codeImageOptions.geminiMode)?.label() ??
                            codeImageOptions.geminiMode}
                        </span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          {#each geminiImageModes as opt (opt.value)}<Select.Item value={opt.value} label={opt.label()}>
                              {opt.label()}
                            </Select.Item>{/each}
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                  </ConnectControlRow>

                  <ConnectControlRow label={m.connect_gemini_aspect_ratio()} labelFor="code-gemini-aspect">
                    <Select.Root
                      type="single"
                      bind:value={
                        () => codeImageOptions.geminiAspectRatio,
                        (value: string) => {
                          codeImageOptions.geminiAspectRatio = value as GeminiImageAspectRatio
                        }
                      }>
                      <Select.Trigger id="code-gemini-aspect" class="w-full min-w-0">
                        <span class="truncate">{codeImageOptions.geminiAspectRatio}</span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          {#each geminiAspectRatios as ratio (ratio)}<Select.Item value={ratio} label={ratio}>
                              {ratio}
                            </Select.Item>{/each}
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                  </ConnectControlRow>

                  <ConnectControlRow label={m.connect_gemini_image_size()} labelFor="code-gemini-size">
                    <Select.Root
                      type="single"
                      bind:value={
                        () => codeImageOptions.geminiImageSize,
                        (value: string) => {
                          codeImageOptions.geminiImageSize = value as GeminiImageSize
                        }
                      }>
                      <Select.Trigger id="code-gemini-size" class="w-full min-w-0">
                        <span class="truncate">{codeImageOptions.geminiImageSize}</span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          {#each geminiImageSizes as sz (sz)}<Select.Item value={sz} label={sz}>
                              {sz}
                            </Select.Item>{/each}
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                  </ConnectControlRow>

                  <ConnectControlRow
                    label={m.connect_gemini_candidate_count()}
                    labelFor="code-gemini-candidates"
                    hint={m.connect_gemini_candidate_count_hint()}>
                    <Input
                      id="code-gemini-candidates"
                      type="number"
                      min={1}
                      max={10}
                      step={1}
                      bind:value={
                        () => String(codeImageOptions.geminiCandidateCount),
                        (value: string) => {
                          const parsed = Number.parseInt(value, 10)
                          if (!Number.isNaN(parsed)) codeImageOptions.geminiCandidateCount = clampImageCount(parsed)
                        }
                      } />
                  </ConnectControlRow>

                  <ConnectControlRow
                    label={m.connect_gemini_stream_mode()}
                    labelFor="code-gemini-stream"
                    hint={codeImageOptions.geminiStream ? m.connect_gemini_stream_hint() : undefined}>
                    <Select.Root
                      type="single"
                      bind:value={
                        () => (codeImageOptions.geminiStream ? 'stream' : 'unary'),
                        (value: string) => {
                          codeImageOptions.geminiStream = value === 'stream'
                        }
                      }>
                      <Select.Trigger id="code-gemini-stream" class="w-full min-w-0">
                        <span class="truncate">
                          {codeImageOptions.geminiStream ? m.connect_gemini_stream_on() : m.connect_gemini_stream_off()}
                        </span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          <Select.Item value="unary" label={m.connect_gemini_stream_off()}>
                            {m.connect_gemini_stream_off()}
                          </Select.Item>
                          <Select.Item value="stream" label={m.connect_gemini_stream_on()}>
                            {m.connect_gemini_stream_on()}
                          </Select.Item>
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                  </ConnectControlRow>
                </SettingsSection>
              {/if}
            </section>

            <section class="flex min-h-0 min-w-0 flex-col" aria-labelledby="code-output-title">
              <div class="mb-3.5 flex shrink-0 flex-wrap items-start justify-between gap-4">
                <h2 id="code-output-title" class="route-section-title">
                  {m.connect_generated_request()}
                </h2>
                <Button onclick={copyGeneratedCode} disabled={!codeModel || !selectedCodeKey}>
                  <ClipboardCopyIcon data-icon="inline-start" />{m.common_copy()}
                </Button>
              </div>
              <Tabs.Root bind:value={codeLanguage} class="min-h-0 flex-1">
                <Tabs.List class="shrink-0" aria-label={m.connect_code_language()}>
                  {#each ['python', 'typescript', 'curl'] as language (language)}<Tabs.Trigger value={language}>
                      {language === 'typescript' ? 'TypeScript' : language === 'python' ? 'Python' : 'cURL'}
                    </Tabs.Trigger>{/each}
                </Tabs.List>
                <Tabs.Content value={codeLanguage} class="mt-3 min-h-0 data-active:flex data-active:flex-col">
                  {#if codeModel}
                    <pre class="route-code-plane min-h-96 flex-1">{generatedCode}</pre>
                    {#if !selectedCodeKey}
                      <Alert.Root class="mt-3 shrink-0" variant="warning" role="status">
                        {#if codeKeys.length === 0}
                          <Alert.Title>{m.connect_no_eligible_key()}</Alert.Title>
                          <Alert.Description>
                            {apiKeys.length
                              ? m.connect_no_eligible_key_description()
                              : m.connect_create_key_description()}
                          </Alert.Description>
                        {:else}
                          <Alert.Description>
                            {m.connect_select_api_key_using_sample_current_output_contains()}
                          </Alert.Description>
                        {/if}
                      </Alert.Root>
                    {/if}
                  {:else}
                    <Empty.Root class="min-h-72 border-y">
                      <Empty.Header>
                        {#if codeModels.length}
                          <Empty.Title>{m.common_select_model()}</Empty.Title>
                        {:else if codeIsImage}
                          <Empty.Title>{m.connect_no_image_models()}</Empty.Title>
                          <Empty.Description>
                            {m.connect_no_image_models_description()}
                          </Empty.Description>
                        {:else}
                          <Empty.Title>{m.connect_add_model_first()}</Empty.Title>
                          <Empty.Description>
                            {m.connect_connect_model_service_add_model_generating_code()}
                          </Empty.Description>
                        {/if}
                      </Empty.Header>{#if codeModels.length === 0}<Empty.Content>
                          <Button onclick={() => manageResource('/models')}>{m.connect_go_models()}</Button>
                        </Empty.Content>{/if}
                    </Empty.Root>
                  {/if}
                </Tabs.Content>
              </Tabs.Root>
            </section>
          </div>
        </Tabs.Content>

        <Tabs.Content value="mcp" class="mt-5 min-h-0 data-active:flex data-active:flex-col">
          {#if tab === 'mcp'}
            <div
              class="grid gap-6 @min-[68rem]/connect:min-h-0 @min-[68rem]/connect:flex-1 @min-[68rem]/connect:grid-cols-[minmax(20rem,24rem)_minmax(0,1fr)] @min-[68rem]/connect:grid-rows-[minmax(0,1fr)]">
              <section
                class="min-w-0 space-y-5 @min-[68rem]/connect:min-h-0 @min-[68rem]/connect:overflow-y-auto"
                aria-labelledby="mcp-controls-title">
                <h2 id="mcp-controls-title" class="sr-only">{m.connect_mcp_setup()}</h2>
                <SettingsSection id="connect-mcp-access" title={m.connect_section_mcp_access()}>
                  <ConnectControlRow label={m.common_api_key()} labelFor="mcp-key">
                    {#snippet headerAction()}
                      {#if selectedMcpKey}
                        {@render keyHeaderActions()}
                      {/if}
                    {/snippet}
                    <Select.Root
                      type="single"
                      bind:value={
                        () => selectedMcpKey?.id ?? '',
                        (value: string) => {
                          mcpKeyId = value
                        }
                      }
                      disabled={activeKeys.length === 0}>
                      <Select.Trigger id="mcp-key" class="w-full min-w-0">
                        <span class="truncate">
                          {selectedMcpKey
                            ? `${selectedMcpKey.name} · ${maskApiKey(selectedMcpKey.key)}`
                            : m.connect_select_api_key()}
                        </span>
                      </Select.Trigger>
                      <Select.Content>
                        <Select.Group>
                          {#each activeKeys as key (key.id)}
                            <Select.Item value={key.id} label={key.name}>
                              {key.name} · {maskApiKey(key.key)}
                            </Select.Item>
                          {/each}
                        </Select.Group>
                      </Select.Content>
                    </Select.Root>
                    {#snippet below()}
                      {#if activeKeys.length === 0}
                        <p class="text-xs text-muted-foreground">{m.connect_mcp_no_active_keys()}</p>
                      {:else if !selectedMcpKey}
                        <p class="text-xs text-muted-foreground">{m.connect_mcp_select_key_hint()}</p>
                      {/if}
                      {#if !selectedMcpKey}
                        {@render emptyKeyActions()}
                      {/if}
                    {/snippet}
                  </ConnectControlRow>
                </SettingsSection>

                {#if !hasConnectMcpSlot && selectedMcpKey}
                  <div class="mt-4">
                    <StatusIndicator
                      tone="healthy"
                      label={m.connect_mcp_project_scope({
                        project: selectedMcpKey.project_name || selectedMcpKey.project_id,
                      })} />
                  </div>
                {/if}
              </section>

              {#if hasConnectMcpSlot}
                <section class="flex min-h-0 min-w-0 flex-col" aria-labelledby="mcp-output-title">
                  <ExtensionSlot
                    slot="connect:mcp-endpoints"
                    {capabilities}
                    props={{ host, apiKey: selectedMcpKey, capabilities }}
                    class="min-h-0 flex-1" />
                </section>
              {:else}
                <section class="flex min-h-0 min-w-0 flex-col gap-4" aria-labelledby="mcp-output-title">
                  <div class="flex flex-col gap-1 border-b pb-3">
                    <div class="flex items-center justify-between gap-2">
                      <span class="text-xs font-medium text-muted-foreground">
                        {m.connect_mcp_endpoint_url_label()}
                      </span>
                      <a
                        href={resolve(adminPath('logs') + '?tab=platform-errors&domain=mcp')}
                        class="text-xs text-primary underline underline-offset-2">
                        {m.observation_platform_errors()}
                      </a>
                    </div>
                    <TechnicalValue value={builtinMcpUrl} copyable />
                  </div>

                  <div class="flex shrink-0 flex-wrap items-center justify-between gap-4">
                    <h2 id="mcp-output-title" class="route-section-title font-structural">
                      {m.connect_mcp_config_heading()}
                    </h2>
                    <Button onclick={copyGeneratedMcpSnippet} disabled={!selectedMcpKey}>
                      <ClipboardCopyIcon data-icon="inline-start" />{mcpSnippetFormat === 'json'
                        ? m.connect_mcp_copy_json()
                        : m.connect_mcp_copy_curl()}
                    </Button>
                  </div>

                  <Tabs.Root bind:value={mcpSnippetFormat} class="min-h-0 flex-1">
                    <Tabs.List class="shrink-0" aria-label={m.connect_mcp_config_heading()}>
                      <Tabs.Trigger value="json">{m.connect_mcp_snippet_json_tab()}</Tabs.Trigger>
                      <Tabs.Trigger value="curl">{m.connect_mcp_snippet_curl_tab()}</Tabs.Trigger>
                    </Tabs.List>
                    <Tabs.Content value={mcpSnippetFormat} class="mt-3 min-h-0 data-active:flex data-active:flex-col">
                      <pre class="route-code-plane min-h-96 flex-1">{generatedMcpSnippet}</pre>
                    </Tabs.Content>
                  </Tabs.Root>
                </section>
              {/if}
            </div>
          {/if}
        </Tabs.Content>
      </Tabs.Root>
    {/if}
  </div>
</div>

<style>
/* 工作区（内容容器）宽度达到 68rem 才分栏：页面限定高度，预览填满余量，代码与过高的控件列分别滚动；单栏由主页面滚动。 */
.connect-page {
  min-height: calc(100svh - 5rem);
}
@container connect (min-width: 68rem) {
  .connect-page {
    height: calc(100svh - 5rem);
  }
  .route-code-plane {
    min-height: 0;
    max-height: none;
  }
}
@media (max-width: 767px) {
  .connect-page {
    min-height: calc(100svh - 4.5rem);
  }
}
</style>
