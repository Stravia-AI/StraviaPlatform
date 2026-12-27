import { apiBase, authenticatedFetch, decodeAdmin, isTauri } from '#lib/auth.js'

export type HttpMethod = 'DELETE' | 'GET' | 'HEAD' | 'PATCH' | 'POST' | 'PUT'

/** Send an authenticated API request, returning decoded data or rejecting on abort or API failure. */
export async function adminRequest<T>(
  method: HttpMethod,
  path: string,
  body?: unknown,
  retryOnUnauthorized = method === 'GET' || method === 'HEAD',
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

export async function proxyBase(): Promise<string> {
  if (!isTauri) return window.location.origin
  return (await apiBase()).slice(0, -'/api/v1'.length)
}

export async function catalogLogoUrl(providerId: string): Promise<string> {
  if (!/^[a-zA-Z0-9_-]{1,128}$/.test(providerId)) throw new TypeError('Invalid provider ID')
  return `${await apiBase()}/catalog/providers/${providerId}/logo`
}
