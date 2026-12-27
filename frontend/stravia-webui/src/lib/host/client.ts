import { apiBase, authenticatedFetch, parseResourceBlockers } from '#lib/auth.js'
import { hasFailureState, row as record, validEnvelope } from '#lib/response-checks.js'
import type { ResourceBlocker } from '#lib/types/worker.js'

export { isTauri, parseResourceBlockers as extractResourceBlockers } from '#lib/auth.js'
export { capabilitiesQueryKey, PROXY_MODE_NONE } from '#lib/admin-client.js'
export { localizeBackendErrorMessage as formatBackendError } from '#lib/backend-error.js'
export type { ResourceBlocker }

export interface HostRequestOptions {
  method: 'GET' | 'HEAD' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'
  /** Relative to the admin API base, including the leading slash. */
  path: string
  body?: unknown
  headers?: HeadersInit
  idempotencyKey?: string
  cache?: RequestCache
  timeoutMs?: number
  signal?: AbortSignal
  retryOnUnauthorized?: boolean
  rawEnvelope?: boolean
}

export interface HostResponse<T> {
  status: number
  headers: Headers
  data: T
}

export class HostApiError extends Error {
  readonly params?: Record<string, unknown>
  readonly commitState?: 'none' | 'partial' | 'committed' | 'unknown'
  readonly retryable?: boolean
  readonly retryAfter?: string
  readonly retryAfterMs?: number
  readonly field?: string
  readonly blockers: ResourceBlocker[]

  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    details: Record<string, unknown> = {},
  ) {
    super(message)
    this.name = 'HostApiError'
    const state = details.commit_state
    if (state === 'none' || state === 'partial' || state === 'committed' || state === 'unknown')
      this.commitState = state
    if (typeof details.retryable === 'boolean') this.retryable = details.retryable
    this.retryAfter = nonBlank(details.retry_after)
    const ms = details.retry_after_ms
    if (typeof ms === 'number' && Number.isFinite(ms) && ms >= 0) this.retryAfterMs = ms
    if (typeof details.field === 'string') this.field = details.field
    if (record(details.params)) this.params = details.params
    this.blockers = parseResourceBlockers({ blockers: details.blockers ?? this.params?.blockers })
  }
}

function nonBlank(value: unknown): string | undefined {
  return typeof value === 'string' ? value.trim() || undefined : undefined
}

export function normalizeApiError(payload: unknown, status = 0, retryAfter?: string): HostApiError {
  if (payload instanceof HostApiError) return payload
  const outer = record(payload) ? payload : {}
  const details = record(outer.error) ? { ...outer, ...outer.error } : outer
  const legacy = nonBlank(outer.error)
  const code = nonBlank(details.code) ?? legacy ?? 'request_failed'
  const message = nonBlank(details.message) ?? legacy ?? code
  const header = nonBlank(retryAfter)
  return new HostApiError(status, code, message, header ? { ...details, retry_after: header } : details)
}

function unsafePathname(pathname: string): boolean {
  return /%2f/i.test(pathname) || /\/(?:\.|%2e){2}(?:\/|$)/i.test(pathname)
}

async function adminUrl(path: string): Promise<URL> {
  // URL parsing can strip controls and collapse parent segments before validation.
  for (const char of path) {
    const code = char.charCodeAt(0)
    if (code < 32 || code === 127) throw new TypeError('Invalid admin API path')
  }
  if (
    !path.startsWith('/') ||
    path.startsWith('//') ||
    path.includes('\\') ||
    path.includes('#') ||
    unsafePathname(path.split('?', 1)[0])
  ) {
    throw new TypeError('Invalid admin API path')
  }
  const root = await apiBase()
  const base = root.startsWith('/')
    ? new URL(root, globalThis.window?.location.origin ?? 'http://localhost')
    : new URL(root)
  const url = new URL(base.href + path)
  if (
    unsafePathname(url.pathname) ||
    url.origin !== base.origin ||
    (url.pathname !== base.pathname && !url.pathname.startsWith(`${base.pathname}/`))
  ) {
    throw new TypeError('Path outside admin API base')
  }
  return url
}

export async function buildAdminWsUrl(path: string): Promise<string> {
  const url = await adminUrl(path)
  if (url.protocol !== 'http:' && url.protocol !== 'https:') throw new TypeError('Invalid admin API protocol')
  url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
  return url.href
}

export function hostRequest<T>(options: HostRequestOptions & { rawEnvelope: true }): Promise<HostResponse<T>>
export function hostRequest<T>(options: HostRequestOptions & { rawEnvelope?: false }): Promise<T>
export function hostRequest<T>(options: HostRequestOptions): Promise<T | HostResponse<T>>
export async function hostRequest<T>(options: HostRequestOptions): Promise<T | HostResponse<T>> {
  const { method, path, body, idempotencyKey, cache = 'no-store', timeoutMs = 15000 } = options
  const read = method === 'GET' || method === 'HEAD'
  const headers = new Headers(options.headers)
  if (!read) headers.set('X-Stravia-CSRF', '1')
  if (idempotencyKey) headers.set('Idempotency-Key', idempotencyKey)
  if (cache === 'no-store') headers.set('Cache-Control', 'no-store')
  if (!headers.has('Accept')) headers.set('Accept', 'application/json')
  const form = body instanceof FormData
  if (form) headers.delete('Content-Type')
  else if (body !== undefined) headers.set('Content-Type', 'application/json')

  // Cover both authentication/dispatch and response consumption, even when a pending operation ignores abort.
  if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) throw new RangeError('timeoutMs must be positive and finite')
  options.signal?.throwIfAborted()
  const deadline = new AbortController()
  const signal = options.signal ? AbortSignal.any([options.signal, deadline.signal]) : deadline.signal
  const timer = setTimeout(() => deadline.abort(new DOMException('Request timed out', 'TimeoutError')), timeoutMs)
  let abort!: () => void
  const cancelled = new Promise<never>((_, reject) => {
    abort = () => reject(signal.reason instanceof Error ? signal.reason : new DOMException('Aborted', 'AbortError'))
    signal.addEventListener('abort', abort, { once: true })
  })
  try {
    await Promise.race([adminUrl(path), cancelled])
    const request = authenticatedFetch(
      path,
      { method, headers, cache, signal, body: form ? body : JSON.stringify(body) },
      options.retryOnUnauthorized ?? read,
    )
    const response = await Promise.race([request, cancelled])
    const text = await Promise.race([response.text(), cancelled])
    const retryAfter = response.headers.get('Retry-After') ?? undefined
    let payload: unknown
    if (text) {
      try {
        payload = JSON.parse(text)
      } catch {
        if (response.ok)
          throw new HostApiError(response.status, 'invalid_json', 'Invalid API response', { retry_after: retryAfter })
      }
    }
    if (!response.ok) throw normalizeApiError(payload, response.status, retryAfter)
    // 扩展还可返回裸领域记录，其中空 error 字段不代表失败。
    let data = payload
    if (record(payload)) {
      if ('data' in payload) {
        if (!validEnvelope(payload)) throw normalizeApiError(payload, response.status, retryAfter)
        data = payload.data
      } else if (
        hasFailureState(payload) ||
        record(payload.error) ||
        nonBlank(payload.error) ||
        nonBlank(payload.code)
      ) {
        throw normalizeApiError(payload, response.status, retryAfter)
      }
    }
    return options.rawEnvelope ? { status: response.status, headers: response.headers, data: data as T } : (data as T)
  } finally {
    clearTimeout(timer)
    signal.removeEventListener('abort', abort)
  }
}
