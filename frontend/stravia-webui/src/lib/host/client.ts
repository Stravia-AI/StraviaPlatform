import { apiBase, authenticatedFetch, parseResourceBlockers } from '#lib/auth.js'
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

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

export class HostApiError extends Error {
  readonly params?: Record<string, unknown>
  readonly commitState?: 'none' | 'partial' | 'committed' | 'unknown'
  readonly retryable?: boolean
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
    if (typeof details.retry_after_ms === 'number') this.retryAfterMs = details.retry_after_ms
    if (typeof details.field === 'string') this.field = details.field
    if (record(details.params)) this.params = details.params
    this.blockers = parseResourceBlockers({ blockers: details.blockers ?? this.params?.blockers })
  }
}

export function normalizeApiError(payload: unknown, status = 0): HostApiError {
  if (payload instanceof HostApiError) return payload
  const outer = record(payload) ? payload : {}
  const details = record(outer.error) ? { ...outer, ...outer.error } : outer
  const legacy = typeof outer.error === 'string' ? outer.error : undefined
  const code = typeof details.code === 'string' ? details.code : legacy || 'request_failed'
  const message = typeof details.message === 'string' ? details.message : legacy || code
  return new HostApiError(status, code, message, details)
}

export async function buildAdminWsUrl(path: string): Promise<string> {
  const url = new URL(`${await apiBase()}${path}`, window.location.origin)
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
  const deadline = AbortSignal.timeout(timeoutMs)
  const signal = options.signal ? AbortSignal.any([options.signal, deadline]) : deadline
  signal.throwIfAborted()
  let abort!: () => void
  const cancelled = new Promise<never>((_, reject) => {
    abort = () => reject(signal.reason instanceof Error ? signal.reason : new DOMException('Aborted', 'AbortError'))
    signal.addEventListener('abort', abort, { once: true })
  })
  try {
    const request = authenticatedFetch(
      path,
      { method, headers, cache, signal, body: form ? body : JSON.stringify(body) },
      options.retryOnUnauthorized ?? read,
    )
    const response = await Promise.race([request, cancelled])
    const text = await Promise.race([response.text(), cancelled])
    let payload: unknown
    if (text) {
      try {
        payload = JSON.parse(text)
      } catch {
        if (response.ok) throw new HostApiError(response.status, 'invalid_json', 'Invalid API response')
      }
    }
    if (!response.ok || (record(payload) && payload.error != null)) throw normalizeApiError(payload, response.status)
    const data = (record(payload) && 'data' in payload ? payload.data : payload) as T
    return options.rawEnvelope ? { status: response.status, headers: response.headers, data } : data
  } finally {
    signal.removeEventListener('abort', abort)
  }
}
