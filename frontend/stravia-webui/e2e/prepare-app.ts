import { guardMocks } from './mock-contract'
import type { ProjectGetResponse, ProjectListResponse } from '../src/lib/generated/admin/types.gen'
import { emptyStats } from './stats-fixtures'
import type { BrowserContext, Page, Route } from '@playwright/test'
import type { ImageCompressionSettings } from '../src/lib/admin-client'
import type { UpdateStatus } from '../src/lib/product-update'
import type { CapabilitiesResponse, ProviderMetadata, UserSpend } from '../src/lib/types'

export function projectCapabilitiesFixture(project_id: string, enabled = false) {
  const inherited = {
    mode: 'inherit',
    override: { mode: 'inherit' },
    effective: { enabled: false },
    global_enabled: false,
  }
  const generation = {
    ...inherited,
    validation: { valid: false, code: 'media_generation_no_eligible_routes', message: null },
  }
  const understanding = {
    ...inherited,
    effective: { enabled: false, model_id: null, thinking_level: null, state: 'disabled', eligible_models: [] },
  }
  return {
    project_id,
    web_search: {
      ...inherited,
      global_enabled: enabled,
      effective: {
        enabled,
        revision: 1,
        updated_at: '',
        backend: enabled ? { kind: 'external', route_id: 'search' } : null,
      },
    },
    web_fetch: { mode: 'inherit', override: { mode: 'inherit' }, effective: { enabled } },
    media_understanding: {
      image: understanding,
      audio: {
        ...understanding,
        effective: {
          ...understanding.effective,
          mode: 'native_inference',
          eligible_text_models: [],
          eligible_stt_routes: [],
        },
      },
    },
    media_generation: { image: generation, speech: generation },
    reversible_redaction: {
      ...inherited,
      effective: { enabled: false, disabled_builtin_rules: [], global_custom_rule_overrides: {} },
    },
  }
}

export function routePage(items: unknown[]) {
  return { items, total: items.length }
}

export const defaultImageCompressionSettings = {
  enabled: true,
  tool_results_static: true,
  budget_watermark: true,
  min_source_bytes: 256 * 1024,
  max_edge: 1568,
  jpeg_quality: 80,
  trigger_total_bytes: 24 * 1024 * 1024,
  target_total_bytes: 16 * 1024 * 1024,
  keep_recent_turns: 2,
} satisfies ImageCompressionSettings

/** Community Edition capabilities: no license and no commercial capabilities. */
export const communityCapabilities = {
  edition: 'ce',
  license_tier: null,
  license_status: null,
  capabilities: [],
  degraded_reason: null,
  auth_mode: 'single_admin',
} satisfies CapabilitiesResponse

/** 当前社区版空实例的滚动额度快照，供全局概览和额度状态测试共用。 */
export const emptyInstanceWindow = {
  version: 1,
  window_seconds: 86_400,
  total: 0,
  limit: 10_000,
  available: 10_000,
  earliest_release_at_ms: null,
}

const codexManualInput = {
  type: 'callback_url',
  label: { 'en-US': 'Callback URL', 'zh-CN': '回调 URL' },
  description: { 'en-US': 'Paste the full callback URL after authorization.', 'zh-CN': '授权后粘贴完整的回调 URL。' },
  secret: false,
} as const

const basePlugin = { id: 'base', name: 'Stravia Base Providers' }

const providerDescriptors = [
  {
    provider_id: 'openai',
    plugin: basePlugin,
    catalog_id: 'openai',
    display_name: 'OpenAI',
    description: 'OpenAI API connections.',
    channels: [
      {
        id: 'default',
        name: { 'en-US': 'OpenAI API', 'zh-CN': 'OpenAI API' },
        description: { 'en-US': 'API key', 'zh-CN': 'API 密钥' },
        auth: null,
        protocol: 'openai-compatible',
        default_base_url: 'https://api.openai.com/v1',
        capabilities: ['infer', 'compact', 'model_discovery', 'config_validation'],
        model_capabilities: [],
      },
    ],
    capabilities: ['infer', 'compact', 'model_discovery', 'config_validation'],
    config_fields: [
      {
        key: 'api_key',
        label: { 'en-US': 'API key', 'zh-CN': 'API 密钥' },
        description: { 'en-US': 'OpenAI API key.', 'zh-CN': 'OpenAI API 密钥。' },
        kind: { type: 'string', multiline: false },
        required: false,
        secret: true,
      },
    ],
    config_groups: [],
    network: { base_url_field: null, extra_origins: [], field_origins: [] },
    data_compat: { config_fields_format: 1, private_state_format: 1, credentials_format: 1, model_metadata_format: 1 },
  },
  {
    provider_id: 'openai-codex',
    plugin: { id: 'openai-codex', name: 'OpenAI Codex' },
    catalog_id: 'openai',
    display_name: 'OpenAI Codex',
    description: 'Codex OAuth account connections.',
    channels: [
      {
        id: 'codex',
        name: { 'en-US': 'Codex', 'zh-CN': 'Codex' },
        description: { 'en-US': 'OAuth account', 'zh-CN': 'OAuth 账号' },
        auth: {
          flow: 'authorization_code',
          callback: {
            bind_host: '127.0.0.1',
            redirect_host: 'localhost',
            path: '/auth/callback',
            port: { kind: 'fixed', primary: 1455, fallback: 1456 },
            manual_redirect_uri: 'http://localhost:1457/auth/callback',
            cancel_path: '/cancel',
          },
          manual_input: codexManualInput,
          supports_refresh_token: true,
        },
        protocol: 'open-responses',
        default_base_url: 'https://chatgpt.com/backend-api/codex',
        capabilities: [
          'infer',
          'compact',
          'search',
          'media_image',
          'auth_oauth',
          'model_discovery',
          'allowance',
          'config_validation',
        ],
        model_capabilities: [],
      },
    ],
    capabilities: [
      'infer',
      'compact',
      'search',
      'media_image',
      'auth_oauth',
      'model_discovery',
      'allowance',
      'config_validation',
    ],
    config_fields: [],
    config_groups: [],
    network: {
      base_url_field: null,
      extra_origins: [
        { scheme: 'https', host: 'auth.openai.com' },
        { scheme: 'https', host: 'chatgpt.com' },
      ],
      field_origins: [],
    },
    data_compat: { config_fields_format: 1, private_state_format: 1, credentials_format: 1, model_metadata_format: 1 },
  },
  {
    provider_id: 'anthropic',
    plugin: basePlugin,
    catalog_id: 'anthropic',
    display_name: 'Anthropic',
    description: 'Anthropic API connections.',
    channels: [
      {
        id: 'default',
        name: { 'en-US': 'Anthropic API', 'zh-CN': 'Anthropic API' },
        description: { 'en-US': 'API key', 'zh-CN': 'API 密钥' },
        auth: null,
        protocol: 'anthropic-messages',
        default_base_url: 'https://api.anthropic.com',
        capabilities: ['infer', 'compact', 'model_discovery', 'config_validation'],
        model_capabilities: [],
      },
    ],
    capabilities: ['infer', 'compact', 'model_discovery', 'config_validation'],
    config_fields: [
      {
        key: 'api_key',
        label: { 'en-US': 'API key', 'zh-CN': 'API 密钥' },
        description: {
          'en-US': 'Anthropic API key for the default channel.',
          'zh-CN': '默认渠道的 Anthropic API 密钥。',
        },
        kind: { type: 'string', multiline: false },
        required: false,
        secret: true,
      },
    ],
    config_groups: [],
    network: { base_url_field: null, extra_origins: [], field_origins: [] },
    data_compat: { config_fields_format: 1, private_state_format: 1, credentials_format: 1, model_metadata_format: 1 },
  },
  {
    provider_id: 'openai-compatible',
    plugin: basePlugin,
    catalog_id: null,
    display_name: 'OpenAI Compatible',
    description: 'Bring your own OpenAI-compatible endpoint.',
    channels: [
      {
        id: 'default',
        name: { 'en-US': 'Default', 'zh-CN': '默认' },
        description: { 'en-US': 'Bring your own endpoint', 'zh-CN': '自定义端点' },
        auth: null,
        protocol: 'openai-compatible',
        default_base_url: null,
        capabilities: ['infer', 'model_discovery'],
        model_capabilities: [],
      },
    ],
    capabilities: ['infer', 'model_discovery'],
    config_fields: [
      {
        key: 'apiKey',
        label: { 'en-US': 'API key', 'zh-CN': 'API 密钥' },
        description: { 'en-US': 'Credential sent to the configured endpoint.', 'zh-CN': '发送给配置端点的凭据。' },
        kind: { type: 'string', multiline: false },
        required: true,
        secret: true,
      },
    ],
    config_groups: [],
    network: { base_url_field: null, extra_origins: [], field_origins: [] },
    data_compat: { config_fields_format: 1, private_state_format: 1, credentials_format: 1, model_metadata_format: 1 },
  },
] satisfies ProviderMetadata[]

const settingValues: Record<string, unknown> = {
  artifact_settings: {
    client_base_url: 'https://client.example/stravia',
    external_signed_downloads: false,
    file_public_base_url: null,
    s3: null,
    image_compression: defaultImageCompressionSettings,
  },
  log_retention_days: 7,
  outbound_proxy: { proxies: [] },
  update_proxy_mode: 'none',
  platform_tool_display: 'auto',
  reversible_redaction_enabled: false,
  rpm_admission: { preferred_wait_ms: 5000, total_wait_ms: 30000, queue_capacity: 128, destinations: [] },
}
export function settingResponse(route: Route, stored?: unknown) {
  const request = route.request(),
    key = new URL(request.url()).pathname.split('/').at(-1)!
  const change = request.method() === 'PUT' ? request.postDataJSON() : undefined
  let value = change?.setting.value ?? stored ?? settingValues[key]
  if (key === 'artifact_settings') {
    const s3 = value.s3
    value = {
      worker_s3_presigned_downloads: false,
      image_compression: defaultImageCompressionSettings,
      ...value,
      s3: s3
        ? {
            endpoint: s3.endpoint,
            bucket: s3.bucket,
            region: s3.region,
            credentials_expires_at: s3.credentials_expires_at,
          }
        : null,
    }
  }
  if (key === 'outbound_proxy')
    value = {
      proxies: value.proxies.map((p: { id: string; name: string; url: string }) => {
        const url = new URL(p.url)
        const has_credentials = !!url.username || !!url.password
        url.username = ''
        url.password = ''
        return { id: p.id, name: p.name, url: has_credentials ? url.href : p.url, has_credentials }
      }),
    }
  if (key === 'log_retention_days') value = Number(value)
  if (key === 'reversible_redaction_enabled') value = value === true || value === 'true'
  return { revision: change ? change.revision + 1 : 0, setting: { key, value } }
}

interface DesktopOptions {
  state: Record<string, unknown>
  locale?: 'en-US' | 'zh-CN'
  failing?: string[]
  clipboard?: 'ok' | 'denied'
}

/** Install the browser-side native boundary before navigating to a Desktop surface. */
export async function installDesktop(page: Page, options: DesktopOptions): Promise<void> {
  await page.addInitScript(
    (init) => {
      const callbacks = new Map<number, (event: unknown) => void>()
      const listeners: ((event: unknown) => void)[] = []
      const calls: string[] = []
      let nextId = 1
      const host = window as unknown as Record<string, unknown>
      host.__desktopCalls = calls
      host.__desktopState = init.state
      host.__emitDesktopState = (payload: unknown) => {
        host.__desktopState = payload
        for (const listener of listeners) listener({ event: 'desktop-startup-changed', id: 1, payload })
      }
      host.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} }
      host.__TAURI_INTERNALS__ = {
        metadata: { currentWindow: { label: 'main' }, currentWebview: { windowLabel: 'main', label: 'main' } },
        transformCallback(callback: (event: unknown) => void) {
          const id = nextId++
          callbacks.set(id, callback)
          return id
        },
        unregisterCallback(id: number) {
          callbacks.delete(id)
        },
        async invoke(command: string, args?: { event?: string; handler?: number; input?: unknown; request?: unknown }) {
          await Promise.resolve()
          calls.push(command)
          if (command === 'plugin:event|listen') {
            const handler = callbacks.get(args?.handler ?? -1)
            if (handler && args?.event === 'desktop-startup-changed') listeners.push(handler)
            return args?.handler
          }
          if (command === 'plugin:event|unlisten') return undefined
          if (command === 'get_desktop_startup_state') return host.__desktopState
          if (command === 'get_server_port') return Number(location.port)
          if (command === 'get_admin_session') return { access_token: 'desktop-session' }
          if (
            host.__desktopWorker &&
            (command === 'get_desktop_worker_state' ||
              command === 'disable_desktop_worker' ||
              command === 'import_desktop_worker_offline_package')
          ) {
            const worker = host.__desktopWorker as (command: string, request: unknown) => Promise<unknown>
            return worker(command, args?.request)
          }
          if (command === 'plan_connect_client' || command === 'apply_connect_client') {
            const connect = host.__connectClient as (command: string, input: unknown) => Promise<unknown>
            return connect(command, args?.input)
          }
          if (init.failing.includes(command)) throw new Error('native command failed')
          return undefined
        },
      }
      if (init.clipboard === 'denied') {
        Object.defineProperty(navigator, 'clipboard', {
          configurable: true,
          value: { writeText: () => Promise.reject(new DOMException('denied', 'NotAllowedError')) },
        })
      }
    },
    { state: options.state, failing: options.failing ?? [], clipboard: options.clipboard ?? 'ok' },
  )
  await page.addInitScript((locale) => localStorage.setItem('stravia-locale', locale), options.locale ?? 'en-US')
}

/** 未使用隔离代理的 Server 夹具也会在启动时自行检查更新，不能连接生产更新源。 */
export function productServerEnv(): NodeJS.ProcessEnv {
  return { ...process.env, NO_COLOR: '1', STRAVIA_UPDATER_URL: 'https://updates.invalid' }
}

/** 真实 Server 用例只隔离版本状态和检查，避免新版本发布后出现常驻更新提示。 */
export async function isolateUpdateCheck(context: BrowserContext): Promise<void> {
  const data: UpdateStatus = {
    current_version: '0.0.0',
    channel: 'release',
    revision: 0,
    check_status: 'up-to-date',
    last_success_at: null,
    last_failure: null,
    available_update: null,
    skipped: false,
    download_supported: false,
  }
  await context.route(/\/api\/v1\/updates(?:\/check)?$/, (route) => route.fulfill({ json: { data } }))
}

interface BackgroundMetadata {
  revision: string
  name: string
  position: number
  highlight: number
}

interface AccountPreferences {
  theme: string | null
  palette: string | null
  locale: string | null
  number_scale?: 'international' | 'chinese' | null
  experimental: boolean | null
  background: string | null
  custom: BackgroundMetadata | null
  image: { mime: string; data: string } | null
}

/** Share one map across pages or devices in a test; mock usernames are stable owner IDs. */
export type PreferenceStore = Map<string, AccountPreferences>

interface PreferencePatch extends Partial<Omit<AccountPreferences, 'custom' | 'image'>> {
  owner: string
  custom?: { previous: string | null; value: (BackgroundMetadata & { image?: AccountPreferences['image'] }) | null }
}

function handlePreferences(route: Route, store: PreferenceStore, owner: string | null, path: string) {
  if (!owner) return route.fulfill({ status: 401, json: { error: 'Unauthorized' } })
  const current: AccountPreferences = store.get(owner) ?? {
    theme: null,
    palette: null,
    locale: null,
    number_scale: null,
    experimental: null,
    background: null,
    custom: null,
    image: null,
  }
  const { image, ...preferences } = current
  if (path === '/account/preferences/background') {
    const data = image && current.custom ? { owner, revision: current.custom.revision, ...image } : null
    return route.fulfill({ json: { data } })
  }
  const request = route.request()
  if (request.method() === 'GET') return route.fulfill({ json: { data: { owner, ...preferences } } })
  if (request.method() !== 'PUT') return route.fulfill({ status: 405 })
  const { owner: expected, custom, ...changes } = request.postDataJSON() as PreferencePatch
  if (expected !== owner) return route.fulfill({ status: 403, json: { error: 'Wrong owner' } })
  const next = { ...current, ...changes }
  if (custom) {
    if (custom.previous !== (current.custom?.revision ?? null)) {
      return route.fulfill({ status: 409, json: { error: 'Background changed' } })
    }
    if (custom.value) {
      const { image: upload, ...metadata } = custom.value
      next.custom = metadata
      next.image = upload ?? image
      if (!next.image) return route.fulfill({ status: 400, json: { error: 'Missing image' } })
    } else {
      next.custom = null
      next.image = null
      if (next.background === 'custom') next.background = 'none'
    }
  }
  store.set(owner, next)
  return route.fulfill({ json: { ok: true } })
}

interface AppOptions {
  preferences?: PreferenceStore
  signedOut?: boolean
  seedBrowser?: boolean
}

/** Install isolated API fixtures unless a preference store is supplied. Disable seeding to test a clean browser. */
export async function prepareApp(
  page: Page,
  { preferences = new Map(), signedOut, seedBrowser = true }: AppOptions = {},
): Promise<void> {
  guardMocks(page)
  const project = {
    id: 'default',
    name: 'Default',
    description: '',
    icon: 'orbit',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    is_default: true,
    is_enabled: true,
    allow_all_models: true,
    model_ids: [],
    api_key_count: 0,
    feature_overrides: {},
    rpm_limit: null,
    spend: { spent: '0', next_reset_at: null, reset_at: null },
    spend_available: null,
    spend_limit: null,
    spend_reset_policy: null,
  } satisfies ProjectGetResponse['data']
  let username: string | null = signedOut ? null : 'playwright-admin'
  let webAccessSettings = {
    search_provider_ids: [] as string[],
    fetch_provider_ids: [] as string[],
    fetch_proxy_mode: 'system',
  }
  let updateStatus: UpdateStatus = {
    current_version: '0.1.5',
    channel: 'release',
    revision: 0,
    check_status: 'up-to-date',
    last_success_at: '2026-09-05T00:00:00Z',
    last_failure: null,
    available_update: null,
    skipped: false,
    download_supported: false,
  }
  if (seedBrowser) {
    await page.addInitScript(() => {
      if (localStorage.getItem('stravia-locale') === null) localStorage.setItem('stravia-locale', 'en-US')
      if (localStorage.getItem('stravia-sidebar-state') === null) {
        localStorage.setItem('stravia-sidebar-state', 'expanded')
      }
      if (localStorage.getItem('stravia-theme') === null) localStorage.setItem('stravia-theme', 'system')
    })
  }

  await page.route('**/api/v1/**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')

    if (path === '/api-keys') {
      await route.fulfill({ json: { data: { items: [], total: 0 } } })
      return
    }
    if (path === '/projects' && request.method() === 'GET') {
      await route.fulfill({ json: { data: { items: [project], total: 1 } } satisfies ProjectListResponse })
      return
    }
    if (path === '/projects/default') {
      await route.fulfill({ json: { data: project } satisfies ProjectGetResponse })
      return
    }
    if (/^\/projects\/[^/]+\/capabilities$/.test(path)) {
      await route.fulfill({ json: { data: projectCapabilitiesFixture(path.split('/')[2]) } })
      return
    }
    if (path === '/plugin-marketplace') {
      await route.fulfill({
        json: {
          data: {
            sources: [],
            entries: [],
            bundled: [],
            refreshing: false,
            update_count: 0,
            auto_updates: [],
            pending_auto_updates: [],
          },
        },
      })
      return
    }
    if (path === '/startup') {
      await route.fulfill({ json: { status: 'ready', progress: null } })
      return
    }

    if (path === '/user-quota/spend' && request.method() === 'GET') {
      const data: UserSpend = {
        user_id: 'playwright-admin',
        can_manage: true,
        spend_limit: null,
        spend_available: null,
        spend_reset_policy: null,
        spend: { spent: '0', reset_at: null, next_reset_at: null },
      }
      await route.fulfill({ json: { data } })
      return
    }
    if (path === '/user-quota/rpm' && request.method() === 'GET') {
      await route.fulfill({ json: { data: { rpm_limit: null } } })
      return
    }
    if (path === '/cli/devices' && request.method() === 'GET') {
      await route.fulfill({ json: [] })
      return
    }
    if (path === '/auth/state') {
      await route.fulfill({
        json: { mode: 'server', authenticated: username !== null, setup_authorized: false, username },
      })
      return
    }
    if (path === '/auth/login') {
      username = request.postDataJSON().username
      return route.fulfill({
        json: { data: { username, access_expires_at: 4_102_444_800, session_expires_at: 4_102_444_800 } },
      })
    }
    if (path === '/auth/logout') {
      username = null
      return route.fulfill({ status: 204 })
    }
    if (path === '/auth/refresh' && !username) return route.fulfill({ status: 401 })
    if (path === '/account/preferences' || path === '/account/preferences/background') {
      return handlePreferences(route, preferences, username, path)
    }
    if (path === '/status') {
      await route.fulfill({ json: { status: 'running', version: '1.0' } })
      return
    }
    if (path === '/capabilities') {
      await route.fulfill({ json: communityCapabilities })
      return
    }
    if (path === '/instance-window') {
      await route.fulfill({ json: emptyInstanceWindow })
      return
    }
    if (path === '/updates' || path === '/updates/check') {
      await route.fulfill({ json: { data: updateStatus } })
      return
    }
    if (path === '/updates/notes') {
      await route.fulfill({
        json: {
          data: {
            current_version: updateStatus.current_version,
            target_version: updateStatus.available_update?.version ?? null,
            channel: updateStatus.channel,
            entries: [],
          },
        },
      })
      return
    }
    if (path === '/updates/channel') {
      const channel = request.postDataJSON()?.channel as UpdateStatus['channel']
      updateStatus = {
        ...updateStatus,
        channel,
        revision: updateStatus.revision + 1,
        check_status: 'idle',
        last_success_at: null,
        last_failure: null,
        available_update: null,
        skipped: false,
      }
      await route.fulfill({ json: { data: updateStatus } })
      return
    }
    if (path === '/updates/skipped-version') {
      const version = request.postDataJSON()?.version as string | null
      updateStatus = {
        ...updateStatus,
        revision: updateStatus.revision + 1,
        skipped: version != null && version === updateStatus.available_update?.version,
      }
      await route.fulfill({ json: { data: updateStatus } })
      return
    }

    if (path === '/settings/outbound-proxy/system') {
      await route.fulfill({ json: { data: { source: 'env', detected_url: null } } })
      return
    }
    if (path.startsWith('/settings/')) {
      await route.fulfill({ json: { data: settingResponse(route) } })
      return
    }
    if (path.endsWith('/logo')) {
      await route.fulfill({
        contentType: 'image/svg+xml',
        body: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><path d="M0 0h1v1H0z"/></svg>',
      })
      return
    }
    if (path === '/vendors') {
      await route.fulfill({ json: { data: routePage(providerDescriptors) } })
      return
    }
    if (path === '/providers/actions/configuration-preview') {
      const input = request.postDataJSON() as { base_url?: string }
      await route.fulfill({ json: { data: { base_url: input.base_url ?? '', issues: [], network_permissions: [] } } })
      return
    }
    if (path === '/providers' || path === '/models' || path === '/workers' || path.endsWith('/target-statuses')) {
      await route.fulfill({ json: { data: routePage([]) } })
      return
    }
    if (path === '/catalog/models') {
      await route.fulfill({
        json: {
          data: {
            revision: 'test-catalog',
            generated_at: '2026-08-20T14:01:40Z',
            total: 3,
            items: [
              { id: 'openai/gpt-5.4', name: 'GPT-5.4' },
              { id: 'openai/gpt-5.3-codex-spark', name: 'GPT-5.3 Codex Spark' },
              { id: 'anthropic/claude-opus-4.6', name: 'Claude Opus 4.6' },
            ],
          },
        },
      })
      return
    }
    if (path === '/oauth/sessions/init') {
      await route.fulfill({
        json: {
          data: {
            session_id: 'oauth-session-1',
            vendor_id: 'openai-codex',
            channel: 'codex',
            flow: 'authorization_code',
            auth_url: 'https://auth.openai.example/authorize',
            callback_mode: 'auto',
            listener_state: 'listening',
            listener_port: 1457,
            redirect_uri: 'http://localhost:1457/auth/callback',
            fallback_reason: null,
            manual_input: codexManualInput,
            expires_in: 600,
            interval: 2,
          },
        },
      })
      return
    }
    if (path === '/oauth/sessions/refresh-token') {
      await route.fulfill({
        json: {
          data: {
            session_id: 'oauth-session-refresh-1',
            vendor_id: 'openai-codex',
            channel: 'codex',
            status: 'ready',
            expires_in: 600,
            resource_url: null,
          },
        },
      })
      return
    }
    if (path === '/stats/overview') {
      await route.fulfill({ json: { data: emptyStats.overview } })
      return
    }
    if (path.startsWith('/stats/') && path !== '/stats/runtime-resources') {
      await route.fulfill({ json: { data: [] } })
      return
    }
    if (path === '/stats/runtime-resources') {
      await route.fulfill({ json: { data: null } })
      return
    }
    if (path === '/observations/client-error-groups') {
      await route.fulfill({ json: { data: { items: [], total: 0 } } })
      return
    }
    if (path === '/observations/client-errors') {
      await route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null, snapshot_sequence: 0 } } })
      return
    }
    if (path === '/observations/interactions') {
      const now = Date.now()
      await route.fulfill({
        json: {
          data: {
            anchor_at: now,
            window_index: 0,
            window_start: now - 86_400_000,
            window_end: now,
            roots: [],
            root_total: 0,
            next_cursor: null,
            snapshot_sequence: 0,
          },
        },
      })
      return
    }
    if (path === '/observations/rejections') {
      await route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null, snapshot_sequence: 0 } } })
      return
    }
    if (path === '/observations/debug') {
      await route.fulfill({
        json: {
          data: {
            always_on: true,
            rolling_window_secs: 3600,
            rolling_bytes: 0,
            pinned_bytes: 0,
            retained_bytes: 0,
            pinned_error_count: 0,
            partial_trace_count: 0,
            retention_days: 7,
          },
        },
      })
      return
    }
    if (path === '/performance/recording') {
      await route.fulfill({
        json: { data: { enabled: false, started_at: null, expires_at: null, remaining_ms: 0, max_duration_secs: 900 } },
      })
      return
    }
    if (path === '/observations/platform-errors') {
      await route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null } } })
      return
    }
    if (path === '/observations/events') {
      await route.fulfill({ contentType: 'text/event-stream', body: '' })
      return
    }
    if (path === '/oauth/sessions/oauth-session-1/status') {
      await route.fulfill({
        json: {
          data: {
            status: 'pending',
            auth_url: 'https://auth.openai.example/authorize',
            callback_mode: 'auto',
            listener_state: 'listening',
            listener_port: 1457,
            redirect_uri: 'http://localhost:1457/auth/callback',
            fallback_reason: null,
            manual_input: codexManualInput,
            expires_in: 600,
            interval: 2,
          },
        },
      })
      return
    }
    if (path === '/media-understanding') {
      const disabled = {
        revision: 1,
        enabled: false,
        model_id: null,
        thinking_level: null,
        state: 'disabled',
        eligible_models: [],
      }
      await route.fulfill({
        json: {
          data: {
            image: disabled,
            audio: { ...disabled, mode: 'native_inference', eligible_text_models: [], eligible_stt_routes: [] },
          },
        },
      })
      return
    }
    if (path === '/media-generation/config') {
      const missing = { valid: false, code: 'media_generation_no_eligible_routes', message: null }
      await route.fulfill({
        json: {
          data: {
            revision: 1,
            config: { image: { enabled: false }, speech: { enabled: false } },
            validation: { image: missing, speech: missing },
          },
        },
      })
      return
    }
    if (path === '/media-generation/eligible-routes') {
      await route.fulfill({ json: { data: [] } })
      return
    }
    if (path === '/web-search/config') {
      await route.fulfill({
        json: {
          data: {
            revision: 1,
            enabled: false,
            backend: { kind: 'external', route_id: null },
            updated_at: '2026-08-20T14:01:40Z',
          },
        },
      })
      return
    }
    if (path === '/web-search/external-routes') {
      await route.fulfill({ json: { data: [] } })
      return
    }
    if (path === '/web-access/settings') {
      if (request.method() === 'PUT') {
        const input = request.postDataJSON() as {
          search_provider_ids?: string[]
          fetch_provider_ids?: string[]
          fetch_proxy_mode?: string
        }
        webAccessSettings = {
          search_provider_ids: input.search_provider_ids ?? webAccessSettings.search_provider_ids,
          fetch_provider_ids: input.fetch_provider_ids ?? webAccessSettings.fetch_provider_ids,
          fetch_proxy_mode: input.fetch_proxy_mode ?? webAccessSettings.fetch_proxy_mode,
        }
      }
      await route.fulfill({ json: { data: webAccessSettings } })
      return
    }
    if (path === '/currency') {
      await route.fulfill({ json: { data: { custom: null } } })
      return
    }
    if (path === '/platform-llm') {
      await route.fulfill({
        json: { data: { revision: 1, route_id: null, status: 'unset', route: null, eligible_routes: [] } },
      })
      return
    }

    if (/^\/providers\/[^/]+\/models\/sync-state$/.test(path)) {
      await route.fulfill({
        json: {
          data: {
            automatic_sync: true,
            in_progress: false,
            pause_reason: null,
            last_check: null,
            has_successful_sync: true,
          },
        },
      })
      return
    }
    await route.fulfill({ json: { data: [] } })
  })
}
