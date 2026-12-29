import { queryOptions } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import { adminPath } from '#lib/admin-workspace.js'

export { now } from '@dawnroof/ui/utils/clock'
export { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
export { formatBytes, formatLogTime } from '#lib/format.js'
export { copyText } from '#lib/clipboard.js'
export { cn } from '#lib/utils.js'
export { formatWorkerOsArch } from '#lib/workers.js'
export { openExternalUrl } from '#lib/open-external.js'
export { blockerDisplayId, groupBlockersByKind } from '#lib/resource-conflict.js'

export function workersListQueryOptions() {
  return queryOptions({ queryKey: ['workers'] as const, queryFn: admin.workers.list })
}

export function resolveExtensionHref(path: `/ext/${string}`, query?: Record<string, string>): string {
  const url = new URL(adminPath(path.slice(1)), 'https://host.invalid')
  for (const [key, value] of Object.entries(query ?? {})) url.searchParams.set(key, value)
  return url.pathname + url.search + url.hash
}
