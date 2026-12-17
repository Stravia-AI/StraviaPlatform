import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import type { ResourceBlocker } from '#lib/types/worker.js'

export interface ResourceBlockerGroup {
  kind: string
  items: ResourceBlocker[]
}

export function blockerKindLabel(kind: string, locale: Locale = getLocale()): string {
  const options = { locale }
  switch (kind) {
    case 'route':
      return m.resource_conflict_kind_route({}, options)
    case 'media_generation':
      return m.resource_conflict_kind_media_generation({}, options)
    case 'media_understanding':
    case 'media_understanding_audio':
    case 'media_understanding_audio_stt':
      return m.resource_conflict_kind_media_understanding({}, options)
    case 'web_search':
      return m.resource_conflict_kind_web_search({}, options)
    case 'worker':
      return m.resource_conflict_kind_worker({}, options)
    case 'provider':
      return m.resource_conflict_kind_provider({}, options)
    case 'api_key':
      return m.resource_conflict_kind_api_key({}, options)
    case 'extension_profile':
      return m.resource_conflict_kind_extension({}, options)
    case 'active_task':
      return m.resource_conflict_kind_active_task({}, options)
    case 'model_download_job':
      return m.resource_conflict_kind_model_download_job({}, options)
    default:
      return kind.trim() || m.resource_conflict_kind_other({}, options)
  }
}

/** Link a recognized blocker to its global management page; extensions with no known route return null. */
export function blockerHref(blocker: Pick<ResourceBlocker, 'kind' | 'id'>): string | null {
  const id = blocker.id.trim()
  switch (blocker.kind) {
    case 'route':
      return id ? `/admin/models/${encodeURIComponent(id)}` : '/admin/models'
    case 'media_generation':
      return '/admin/media-generation'
    case 'media_understanding':
    case 'media_understanding_audio':
    case 'media_understanding_audio_stt':
      return '/admin/media-understanding'
    case 'web_search':
      return '/admin/web-search'
    case 'worker':
      return id ? `/admin/workers/${encodeURIComponent(id)}` : '/admin/workers'
    case 'provider':
      return id ? `/admin/providers/${encodeURIComponent(id)}` : '/admin/providers'
    case 'api_key':
      return id ? `/admin/api-keys/${encodeURIComponent(id)}` : '/admin/api-keys'
    default:
      return null
  }
}

/**
 * Returns the blocker ID for monospace display when it carries identity distinct
 * from the human-readable label and optional detail text.
 */
export function blockerDisplayId(blocker: Pick<ResourceBlocker, 'id' | 'label' | 'detail'>): string | null {
  const id = blocker.id.trim()
  if (!id) return null
  if (id === blocker.label.trim()) return null
  if (blocker.detail && id === blocker.detail.trim()) return null
  return id
}

/** Groups blockers by `kind` while preserving first-seen category and item order. */
export function groupBlockersByKind(blockers: readonly ResourceBlocker[]): ResourceBlockerGroup[] {
  const groups = new Map<string, ResourceBlocker[]>()
  for (const blocker of blockers) {
    const existing = groups.get(blocker.kind)
    if (existing) existing.push(blocker)
    else groups.set(blocker.kind, [blocker])
  }
  return [...groups.entries()].map(([kind, items]) => ({ kind, items }))
}
