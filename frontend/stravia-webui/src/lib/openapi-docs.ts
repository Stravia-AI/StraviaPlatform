import { apiBase, isTauri } from '#lib/auth.js'

export const openapiDocsUrlsQueryKey = ['openapi-docs-urls'] as const

export interface OpenApiDocsUrls {
  interactiveDocsUrl: string
  specJsonUrl: string
}

/**
 * Resolve the full interactive OpenAPI docs and OpenAPI 3.1.0 JSON URLs from an
 * admin API base (`/api/v1` on Server, or `http://127.0.0.1:<port>/api/v1` on Desktop).
 */
export function buildOpenApiDocsUrls(base: string, origin?: string): OpenApiDocsUrls {
  const trimmed = base.trim().replace(/\/+$/, '')
  const resolvedBase =
    /^https?:\/\//i.test(trimmed) || !origin
      ? trimmed
      : new URL(trimmed.startsWith('/') ? trimmed : `/${trimmed}`, origin).toString().replace(/\/+$/, '')
  return { interactiveDocsUrl: `${resolvedBase}/docs`, specJsonUrl: `${resolvedBase}/openapi.json` }
}

export function initialOpenApiDocsUrls(): OpenApiDocsUrls | null {
  if (isTauri || typeof window === 'undefined' || !window.location?.origin || window.location.origin === 'null') {
    return null
  }
  return buildOpenApiDocsUrls('/api/v1', window.location.origin)
}

export async function resolveOpenApiDocsUrls(): Promise<OpenApiDocsUrls> {
  const base = await apiBase({ fresh: true })
  const origin =
    typeof window !== 'undefined' && window.location?.origin && window.location.origin !== 'null'
      ? window.location.origin
      : undefined
  return buildOpenApiDocsUrls(base, origin)
}
