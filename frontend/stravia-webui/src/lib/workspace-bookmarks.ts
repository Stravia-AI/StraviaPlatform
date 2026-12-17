import { adminPath, adminResource } from './admin-workspace'
import { projectPath, type ProjectRoute } from './project-workspace'

function connectTab(query: Pick<URLSearchParams, 'get'>) {
  const tab = query.get('tab')
  return tab === 'code' || tab === 'mcp' ? tab : undefined
}

/** Build a query suffix for a new project. Copy only portable sub-tasks and complete windows, never resource IDs. */
export function projectTaskSearch(task: string, query: Pick<URLSearchParams, 'get' | 'has'>): string {
  if (task === 'chat' && query.get('view') === 'history') return '?view=history'
  if (task === 'connect') {
    const tab = connectTab(query)
    return tab ? `?tab=${tab}` : ''
  }
  if (task !== 'stats' && task !== 'logs') return ''
  const next = new URLSearchParams()
  const tab = query.get('tab')
  if (task === 'logs' && (tab === 'client-errors' || tab === 'upstream-errors')) next.set('tab', tab)
  if (!query.has('start_at') && !query.has('end_at')) {
    const duration = Number(query.get('duration_ms'))
    if (Number.isSafeInteger(duration) && duration > 0) next.set('duration_ms', String(duration))
  } else {
    const start = Number(query.get('start_at'))
    const end = Number(query.get('end_at'))
    if (
      query.get('start_at')?.trim() &&
      Number.isSafeInteger(start) &&
      Number.isSafeInteger(end) &&
      start >= 0 &&
      end > start
    ) {
      next.set('start_at', String(start))
      next.set('end_at', String(end))
    }
  }
  return next.size ? '?' + next.toString() : ''
}

/** Continue an unscoped bookmark only after the user chooses a project. Never forward arbitrary paths or key IDs. */
export function selectedProjectPath(id: string, query: Pick<URLSearchParams, 'get'>): string {
  const task = query.get('task')
  if (task === 'chat') return projectPath(id, task)
  if (task !== 'connect') return projectPath(id)
  const tab = connectTab(query)
  return projectPath(id, task) + (tab ? `?tab=${tab}` : '')
}

/** Resolve an old bookmark without mounting an editor. Undefined means canonical, null waits for extension gates. */
export function bookmarkDestination(
  url: Pick<URL, 'pathname' | 'search' | 'hash'>,
  route: ProjectRoute | null,
  tabs: readonly { view: string }[] | undefined,
): string | null | undefined {
  const { pathname, search, hash } = url
  const searchParams = new URLSearchParams(search)
  const view = searchParams.get('view')
  // The router decodes the project ID. Comparing the raw pathname to a rebuilt URL misses equivalent encodings.
  if (route?.task === 'features' && view && /^\/projects\/[^/]+\/features\/?$/.test(pathname)) {
    if (!tabs) return null
    if (!tabs.some((tab) => tab.view === view)) return projectPath(route.id)
  }
  if (route?.task === '' && view !== null) {
    const query = new URLSearchParams(searchParams)
    query.delete('view')
    let task = ''
    if (view === 'api-keys' || view === 'features') task = view
    else if (view && view !== 'overview') {
      if (!tabs) return null
      if (tabs.some((tab) => tab.view === view)) {
        task = 'features'
        query.set('view', view)
      }
    }
    return projectPath(route.id, task) + (query.size ? `?${query}` : '') + hash
  }
  if (pathname === '/' && !searchParams.has('conversation') && searchParams.get('chat') === 'new')
    return '/projects?task=chat'
  if (pathname === '/connect') {
    const query = new URLSearchParams(searchParams)
    query.set('task', 'connect')
    const id = query.get('project_id')
    if (id && query.getAll('project_id').length === 1 && id !== '.' && id !== '..')
      return selectedProjectPath(id, query)
    const tab = connectTab(query)
    return '/projects?task=connect' + (tab ? `&tab=${tab}` : '')
  }
  if (pathname === '/settings' && (view === 'account' || (view === 'advanced' && hash === '#experimental-features')))
    return '/account' + hash
  if (pathname === '/allowances' || adminResource(pathname) === '/allowances') {
    const id = searchParams.get('provider')
    if (id && id !== '.' && id !== '..') return adminPath(`providers/${encodeURIComponent(id)}?view=allowance`) + hash
    if (pathname !== adminPath('allowances')) return adminPath('allowances') + search + hash
    return
  }
  const destination = adminPath(pathname.slice(1))
  if (!adminResource(destination)) return
  if (pathname.startsWith('/providers/') && searchParams.has('sync')) {
    const query = new URLSearchParams(searchParams)
    query.delete('sync')
    return destination + (query.size ? `?${query}` : '') + hash
  }
  return destination + search + hash
}
