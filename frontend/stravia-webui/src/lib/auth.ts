import * as m from '#lib/paraglide/messages.js'
import type {
  LicenseAcceptanceRequiredDetails,
  OnlineWorkerRef,
  ResourceBlocker,
  WorkerModelLicenseClass,
} from '#lib/types/worker.js'

export class ResourceConflictError extends Error {
  readonly commit_state?: ErrorPayload['commit_state']
  readonly retryable?: boolean
  readonly field?: string
  readonly status = 409 as const
  readonly code = 'resource_in_use' as const
  readonly blockers: ResourceBlocker[]
  readonly params?: Record<string, unknown>

  constructor(message: string, blockers: ResourceBlocker[], params?: Record<string, unknown>) {
    super(message)
    this.name = 'ResourceConflictError'
    this.blockers = blockers
    this.params = params
  }
}

export function isResourceConflictError(error: unknown): error is ResourceConflictError {
  return error instanceof ResourceConflictError
}

export class WorkerQuotaExceededError extends Error {
  readonly status = 409 as const
  readonly code = 'worker_quota_exceeded' as const
  readonly currentOnlineWorker: OnlineWorkerRef
  readonly maxOnlineWorkers: number
  readonly params?: Record<string, unknown>

  constructor(
    message: string,
    currentOnlineWorker: OnlineWorkerRef,
    maxOnlineWorkers: number,
    params?: Record<string, unknown>,
  ) {
    super(message)
    this.name = 'WorkerQuotaExceededError'
    this.currentOnlineWorker = currentOnlineWorker
    this.maxOnlineWorkers = maxOnlineWorkers
    this.params = params
  }
}

export function isWorkerQuotaExceededError(error: unknown): error is WorkerQuotaExceededError {
  return error instanceof WorkerQuotaExceededError
}

export class LicenseAcceptanceRequiredError extends Error {
  readonly status = 412 as const
  readonly code = 'license_acceptance_required' as const
  readonly modelSourceKey: string
  readonly licenseId: string
  readonly licenseClass: WorkerModelLicenseClass
  readonly licenseUrl: string | null
  readonly gated: boolean
  readonly gatedTokenConfigured: boolean
  readonly params?: Record<string, unknown>

  constructor(message: string, details: LicenseAcceptanceRequiredDetails, params?: Record<string, unknown>) {
    super(message)
    this.name = 'LicenseAcceptanceRequiredError'
    this.modelSourceKey = details.model_source_key
    this.licenseId = details.license_id
    this.licenseClass = details.license_class
    this.licenseUrl = details.license_url ?? null
    this.gated = details.gated
    this.gatedTokenConfigured = details.gated_token_configured
    this.params = params
  }
}

export function isLicenseAcceptanceRequiredError(error: unknown): error is LicenseAcceptanceRequiredError {
  return error instanceof LicenseAcceptanceRequiredError
}

const VALID_LICENSE_CLASSES: Record<WorkerModelLicenseClass, true> = {
  commercial_allowed: true,
  conditional: true,
  non_commercial: true,
  unclear: true,
  unknown: true,
}

export function parseLicenseAcceptanceParams(
  params?: Record<string, unknown>,
): LicenseAcceptanceRequiredDetails | null {
  if (!params || typeof params !== 'object') return null
  const modelSourceKey = typeof params.model_source_key === 'string' ? params.model_source_key.trim() : ''
  if (!modelSourceKey) return null
  const licenseId =
    typeof params.license_id === 'string' && params.license_id.trim() ? params.license_id.trim() : 'unknown'
  const rawClass = typeof params.license_class === 'string' ? params.license_class : 'unclear'
  const licenseClass: WorkerModelLicenseClass = Object.hasOwn(VALID_LICENSE_CLASSES, rawClass)
    ? (rawClass as WorkerModelLicenseClass)
    : 'unclear'
  const licenseUrl =
    typeof params.license_url === 'string' && params.license_url.trim() ? params.license_url.trim() : null
  return {
    model_source_key: modelSourceKey,
    license_id: licenseId,
    license_class: licenseClass,
    license_url: licenseUrl,
    gated: Boolean(params.gated),
    gated_token_configured: Boolean(params.gated_token_configured),
  }
}

export function parseWorkerQuotaParams(
  params?: Record<string, unknown>,
): { currentOnlineWorker: OnlineWorkerRef; maxOnlineWorkers: number } | null {
  if (!params || typeof params !== 'object') return null
  const rawWorker = params.current_online_worker
  if (!rawWorker || typeof rawWorker !== 'object') return null
  const workerObj = rawWorker as Record<string, unknown>
  if (typeof workerObj.id !== 'string' || !workerObj.id.trim()) return null
  const name = typeof workerObj.name === 'string' && workerObj.name.trim() ? workerObj.name : workerObj.id
  const rawMax = params.max_online_workers
  const maxOnlineWorkers = typeof rawMax === 'number' && Number.isFinite(rawMax) && rawMax > 0 ? Math.floor(rawMax) : 1
  return { currentOnlineWorker: { id: workerObj.id, name }, maxOnlineWorkers }
}

export function parseResourceBlockers(params?: Record<string, unknown>): ResourceBlocker[] {
  const raw = params?.blockers
  if (!Array.isArray(raw)) return []
  return raw.flatMap((entry): ResourceBlocker[] => {
    if (!entry || typeof entry !== 'object') return []
    const item = entry as Record<string, unknown>
    if (typeof item.kind !== 'string' || typeof item.id !== 'string' || typeof item.label !== 'string') return []
    return [
      { kind: item.kind, id: item.id, label: item.label, detail: typeof item.detail === 'string' ? item.detail : null },
    ]
  })
}

export type AuthMode = 'setup' | 'server' | 'desktop' | 'unavailable'

export interface AuthState {
  mode: AuthMode
  authenticated: boolean
  setup_authorized: boolean
  username: string | null
}

export interface SessionSummary {
  username: string | null
  access_expires_at: number
  session_expires_at: number
}

export type DatabaseConfig =
  | { backend: 'sqlite' }
  | {
      backend: 'postgres'
      url: string
      max_connections?: number
      min_connections?: number
      idle_timeout_seconds?: number
    }

interface NativeSession {
  access_token: string
}

interface ErrorPayload {
  message?: string
  blockers?: ResourceBlocker[]
  field?: string
  commit_state?: 'none' | 'partial' | 'committed' | 'unknown'
  retryable?: boolean
  error?: unknown
  code?: string
  params?: Record<string, unknown>
  data?: unknown
  details?: { sync_summary?: import('#lib/types.js').ProviderModelSyncSummary }
}

export const isTauri = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window

let committedDesktopApiBase: string | undefined
let initialDesktopApiBaseFlight: Promise<string> | undefined
let desktopPortRequestSeq = 0
let desktopPortCommittedSeq = 0
let nativeSession: NativeSession | undefined
export class AuthenticationRefreshEvent extends Event {
  constructor(readonly renewal: Promise<boolean>) {
    super('start')
  }
}
export const authenticationRefresh = new EventTarget()
let refreshFlight: Promise<boolean> | undefined
// 每次实际读取绑定当前身份；刷新后的重放使用新信号，旧请求连同未读完的响应体一起失效。
let authEpoch = new AbortController()
function advanceAuthEpoch() {
  const previous = authEpoch
  authEpoch = new AbortController()
  previous.abort()
}
let sessionEpoch = 0
function invalidateSession() {
  sessionEpoch++
  advanceAuthEpoch()
  nativeSession = undefined
  refreshFlight = undefined
}
function checkSession(epoch: number, signal?: AbortSignal | null) {
  signal?.throwIfAborted()
  if (epoch !== sessionEpoch) throw new DOMException('Session changed', 'AbortError')
}

function formatDesktopApiBase(port: number): string | undefined {
  return Number.isInteger(port) && port >= 1 && port <= 65535 ? `http://127.0.0.1:${port}/api/v1` : undefined
}

export function nextDesktopPortSeq(): number {
  return ++desktopPortRequestSeq
}

export function syncDesktopServerPort(port: number, seq?: number): boolean {
  if (!isTauri) return false
  const formatted = formatDesktopApiBase(port)
  if (!formatted) return false
  const effectiveSeq = seq ?? ++desktopPortRequestSeq
  if (effectiveSeq < desktopPortCommittedSeq) return false
  desktopPortCommittedSeq = effectiveSeq
  committedDesktopApiBase = formatted
  return true
}

async function probeDesktopApiBase(seq: number): Promise<string> {
  // Keep the native bridge out of the browser bundle path; it only exists in the Tauri runtime.
  const { invoke } = await import('@tauri-apps/api/core')
  const port = await invoke<number>('get_server_port')
  const formatted = formatDesktopApiBase(port)
  if (!formatted) throw new Error(`Invalid desktop server port: ${String(port)}`)
  if (syncDesktopServerPort(port, seq)) return formatted
  return committedDesktopApiBase ?? formatted
}

export async function apiBase(options?: { fresh?: boolean }): Promise<string> {
  if (!isTauri) return '/api/v1'
  if (options?.fresh) {
    return probeDesktopApiBase(nextDesktopPortSeq())
  }
  if (committedDesktopApiBase) return committedDesktopApiBase
  if (!initialDesktopApiBaseFlight) {
    const flight = probeDesktopApiBase(nextDesktopPortSeq()).finally(() => {
      if (initialDesktopApiBaseFlight === flight) initialDesktopApiBaseFlight = undefined
    })
    initialDesktopApiBaseFlight = flight
  }
  return initialDesktopApiBaseFlight
}

async function acquireNativeSession(): Promise<NativeSession> {
  const epoch = sessionEpoch
  // Keep the native bridge out of ordinary Server web sessions.
  const { invoke } = await import('@tauri-apps/api/core')
  const session = await invoke<NativeSession>('get_admin_session')
  checkSession(epoch)
  nativeSession = session
  return session
}

async function rawFetch(path: string, init: RequestInit = {}, ensureNative = true): Promise<Response> {
  const epoch = sessionEpoch
  checkSession(epoch, init.signal)
  const headers = new Headers(init.headers)
  if (isTauri && ensureNative) {
    const session = nativeSession ?? (await acquireNativeSession())
    headers.set('Authorization', `Bearer ${session.access_token}`)
  }
  const base = await apiBase()
  checkSession(epoch, init.signal)
  const response = await fetch(`${base}${path}`, { ...init, headers, credentials: isTauri ? 'omit' : 'same-origin' })
  checkSession(
    epoch,
    response.status === 401 && (!init.method || init.method === 'GET' || init.method === 'HEAD')
      ? undefined
      : init.signal,
  )
  return response
}

function unsafeHeaders(body: boolean): Headers {
  const headers = new Headers({ 'X-Stravia-CSRF': '1' })
  if (body) headers.set('Content-Type', 'application/json')
  return headers
}

export async function decodeAdmin<T>(response: Response): Promise<T> {
  const text = await response.text()
  const payload = text ? parseJson(text, response.status) : undefined
  const object = payload !== null && typeof payload === 'object' ? (payload as ErrorPayload) : undefined
  if (!response.ok) {
    const structured =
      object?.error !== null && typeof object?.error === 'object'
        ? (object.error as { code?: string; message?: string })
        : undefined
    const message =
      typeof object?.error === 'string'
        ? object.error
        : (structured?.message ?? object?.message ?? `HTTP ${response.status}`)
    const code = structured?.code ?? object?.code
    if (response.status === 409 && code === 'resource_in_use') {
      const params = object?.blockers ? { ...object.params, blockers: object.blockers } : object?.params
      throw Object.assign(new ResourceConflictError(message, parseResourceBlockers(params), params), {
        commit_state: object?.commit_state,
        retryable: object?.retryable,
        field: object?.field,
      })
    }
    if (response.status === 409 && code === 'worker_quota_exceeded') {
      const parsedQuota = parseWorkerQuotaParams(object?.params)
      if (parsedQuota) {
        throw new WorkerQuotaExceededError(
          message,
          parsedQuota.currentOnlineWorker,
          parsedQuota.maxOnlineWorkers,
          object?.params,
        )
      }
    }
    if (response.status === 412 && code === 'license_acceptance_required') {
      const parsedLicense = parseLicenseAcceptanceParams(object?.params)
      if (parsedLicense) {
        throw new LicenseAcceptanceRequiredError(message, parsedLicense, object?.params)
      }
    }
    const error = new Error(message) as Error & {
      code?: string
      params?: Record<string, unknown>
      status?: number
      details?: ErrorPayload['details']
    }
    error.status = response.status
    if (code) error.code = code
    if (object?.params) error.params = object.params
    if (object?.details) error.details = object.details
    if (object?.commit_state) {
      Object.assign(error, { commit_state: object.commit_state, retryable: object.retryable, field: object.field })
    }
    throw error
  }
  if (object?.error != null && 'data' in object) throw new Error(m.frontend_error_invalid_admin_json())
  if (typeof object?.error === 'string' && object.error.trim()) throw new Error(object.error)
  return object && 'data' in object ? (object.data as T) : (payload as T)
}

function parseJson(value: string, status: number): unknown {
  try {
    return JSON.parse(value)
  } catch {
    // 旧实例可能用纯文本返回 404/405，保留状态供调用方判断是否支持该接口。
    throw Object.assign(new Error(m.frontend_error_invalid_admin_json()), { status })
  }
}

export async function getAuthState(): Promise<AuthState> {
  const response = await rawFetch('/auth/state', {}, isTauri)
  return decodeAdmin<AuthState>(response)
}

async function refreshServerSession(): Promise<boolean> {
  const epoch = sessionEpoch
  const run = async (): Promise<boolean> => {
    checkSession(epoch)
    const stateResponse = await rawFetch('/auth/state', {}, false)
    if ((await decodeAdmin<AuthState>(stateResponse)).authenticated) return true
    checkSession(epoch)
    const response = await rawFetch('/auth/refresh', { method: 'POST', headers: unsafeHeaders(false) }, false)
    if (response.status === 401) return false
    if (!response.ok) await decodeAdmin(response)
    return true
  }

  if (typeof navigator !== 'undefined' && navigator.locks) {
    return navigator.locks.request('stravia-admin-session-refresh', { mode: 'exclusive' }, run)
  }
  return run()
}

/** 恢复管理身份，不重放触发 401 的操作。 */
export async function renewAuthentication(): Promise<boolean> {
  const epoch = sessionEpoch
  if (refreshFlight) return refreshFlight
  refreshFlight = (
    isTauri
      ? acquireNativeSession().then(
          () => true,
          () => false,
        )
      : refreshServerSession()
  )
    .then((renewed) => {
      checkSession(epoch)
      if (renewed) advanceAuthEpoch()
      return renewed
    })
    .finally(() => {
      if (epoch === sessionEpoch) refreshFlight = undefined
    })
  authenticationRefresh.dispatchEvent(new AuthenticationRefreshEvent(refreshFlight))
  return refreshFlight
}

export async function restoreAuthentication(state: AuthState): Promise<AuthState> {
  if (state.authenticated || (state.mode !== 'server' && state.mode !== 'unavailable')) return state
  if (!(await renewAuthentication())) return state
  return getAuthState()
}

export async function authenticatedFetch(
  path: string,
  init: RequestInit = {},
  unauthorized: boolean | 'renew-only' = true,
  onReplay?: () => void,
): Promise<Response> {
  const epoch = sessionEpoch
  const retryOnUnauthorized = unauthorized === true
  const contents = path.startsWith('/observations/contents?')
  if (contents && refreshFlight) await refreshFlight
  // 同一会话并发续期只会淘汰旧凭据，不能丢弃不重放请求的响应和提交状态。
  const renewalEpoch = unauthorized === 'renew-only' ? authEpoch.signal : undefined
  const attempt = async () => {
    if (renewalEpoch || (init.method && init.method !== 'GET' && init.method !== 'HEAD' && retryOnUnauthorized))
      return rawFetch(path, init)
    const epoch = authEpoch.signal
    const signal = init.signal ? AbortSignal.any([epoch, init.signal]) : epoch
    const response = await rawFetch(path, { ...init, signal })
    // 已返回的 401 仍可触发共享续期；调用方取消只阻止重放，旧身份则不能续期。
    if (response.status === 401 && retryOnUnauthorized) epoch.throwIfAborted()
    else signal.throwIfAborted()
    return response
  }
  let response = await attempt()
  if (response.status !== 401 || unauthorized === false) return response
  const dispatchSensitive =
    init.method === 'POST' &&
    ['/platform-llm/conversation-title', '/platform-llm/provider-config-group', '/connect-clients/prompts'].includes(
      path.split('?')[0],
    )
  if (dispatchSensitive && !(await expiredBeforeDispatch(response))) return response
  checkSession(epoch, dispatchSensitive || renewalEpoch ? init.signal : undefined)
  if (renewalEpoch?.aborted) return response
  // 旧身份对应的正文已清除。重放不能再用旧验证器取得 304。
  if (contents) {
    const headers = new Headers(init.headers)
    headers.delete('If-None-Match')
    init = { ...init, headers }
  }
  const renewal = renewAuthentication()
  // 只把收到 401 的这次请求绑定到新认证代次，其他在途读取不能借用这次重放。
  if (retryOnUnauthorized) onReplay?.()
  const renewed = await renewal
  // 续期由多个请求共享；已关闭的工作区不能在续期完成后重新发出请求。
  checkSession(epoch, init.signal)
  // 禁止重放的写请求仍返回原始 401 和提交状态，由调用方提示用户核对后手动重试。
  if (renewed && !retryOnUnauthorized) return response
  if (renewed) response = await attempt()
  if (response.status === 401 && (!dispatchSensitive || (await expiredBeforeDispatch(response)))) {
    checkSession(epoch, init.signal)
    if (window.location.pathname !== '/login') authenticationRequired()
  }
  return response
}
async function expiredBeforeDispatch(response: Response) {
  try {
    const data = (await response.clone().json()) as { code?: string; error?: string; commit_state?: string }
    return (
      (data.code ?? data.error) === 'unauthorized' && (data.commit_state === undefined || data.commit_state === 'none')
    )
  } catch {
    return false
  }
}

export async function login(username: string, password: string): Promise<SessionSummary> {
  invalidateSession()
  const response = await rawFetch(
    '/auth/login',
    { method: 'POST', headers: unsafeHeaders(true), body: JSON.stringify({ username, password }) },
    false,
  )
  if (response.ok) advanceAuthEpoch()
  return decodeAdmin<SessionSummary>(response)
}

export async function logout(): Promise<void> {
  invalidateSession()
  if (isTauri) return
  const response = await authenticatedFetch('/auth/logout', { method: 'POST', headers: unsafeHeaders(false) })
  await decodeAdmin<void>(response)
  advanceAuthEpoch()
}

export interface CredentialChangeInput {
  currentPassword: string
  username?: string
  password?: string
}

export interface CredentialChangeResult {
  username?: string | null
  sessions_revoked: boolean
}

async function isSessionExpiredUnauthorized(response: Response): Promise<boolean> {
  try {
    const payload = (await response.clone().json()) as { code?: unknown; error?: unknown }
    const code =
      typeof payload?.code === 'string' ? payload.code : typeof payload?.error === 'string' ? payload.error : ''
    return code !== 'invalid_credentials'
  } catch {
    return true
  }
}

/**
 * Updates the signed-in account's username, password, or both after verifying `currentPassword`.
 *
 * A `401 invalid_credentials` response indicates an incorrect current password and is surfaced to
 * the caller without triggering a session refresh or `/login` redirect.
 */
export async function changeCredentials(input: CredentialChangeInput): Promise<CredentialChangeResult> {
  const body: Record<string, string> = { current_password: input.currentPassword }
  if (input.username !== undefined) body.username = input.username
  if (input.password !== undefined) body.password = input.password
  const init: RequestInit = { method: 'PUT', headers: unsafeHeaders(true), body: JSON.stringify(body) }
  let response = await rawFetch('/auth/credentials', init)
  if (response.status === 401 && (await isSessionExpiredUnauthorized(response))) {
    if (
      !(await renewAuthentication()) ||
      ((response = await rawFetch('/auth/credentials', init)).status === 401 &&
        (await isSessionExpiredUnauthorized(response)))
    ) {
      if (window.location.pathname !== '/login') authenticationRequired()
    }
  }
  if (response.ok) invalidateSession()
  if (response.status === 204) return { sessions_revoked: true }
  return decodeAdmin<CredentialChangeResult>(response)
}

export async function claimSetup(token: string): Promise<void> {
  const response = await rawFetch(
    '/setup/claim',
    { method: 'POST', headers: unsafeHeaders(true), body: JSON.stringify({ token }) },
    false,
  )
  await decodeAdmin<void>(response)
}

export async function testDatabase(database: DatabaseConfig): Promise<void> {
  const response = await rawFetch(
    '/setup/test',
    { method: 'POST', headers: unsafeHeaders(true), body: JSON.stringify({ database }) },
    false,
  )
  await decodeAdmin<void>(response)
}

export async function completeSetup(
  database: DatabaseConfig,
  username: string,
  password: string,
  client_base_url: string,
): Promise<AuthState> {
  const response = await rawFetch(
    '/setup/complete',
    {
      method: 'POST',
      headers: unsafeHeaders(true),
      body: JSON.stringify({ database, username, password, client_base_url }),
    },
    false,
  )
  return decodeAdmin<AuthState>(response)
}

export function authenticationRequired(): never {
  invalidateSession()
  // 管理登录失效只切换页面；以独立 API Key 发出的推理流仍由根布局持有。
  void import('$app/navigation')
    .then(({ goto }) => goto('/login'))
    .catch((error: unknown) => console.warn('Unable to open management login', error))
  throw new Error(m.frontend_error_authentication_required())
}
