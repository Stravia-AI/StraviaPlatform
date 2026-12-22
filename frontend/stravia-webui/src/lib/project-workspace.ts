import { createContext } from 'svelte'
import type { Project } from './types'

/** The shell mounts project pages only for a resolved project. Read the getter reactively inside those pages. */
export const [getProjectWorkspace, provideProjectWorkspace] = createContext<() => Project>()
export const [getProjectStale, provideProjectStale] = createContext<() => boolean>()

/** Project task path segment, or an empty task for the project root. */
export interface ProjectRoute {
  id: string
  task: string
}

/** Never show a cached or late response for a different route, including after leaving the workspace. */
export function workspaceProject<T extends Pick<Project, 'id'>>(
  route: ProjectRoute | null,
  result: T | undefined,
): T | undefined {
  return route && result?.id === route.id ? result : undefined
}

/** Local deletion constraints; the server still checks extension blockers at mutation time. */
export function canDeleteProject(project: Pick<Project, 'is_default' | 'api_key_count'>): boolean {
  return !project.is_default && project.api_key_count === 0
}

/** Read the project and top-level task from a matched SvelteKit route, never a remembered selection. */
export function projectRoute(routeId: string | null, id: string | undefined): ProjectRoute | null {
  const root = '/projects/[id]'
  if (!id || !routeId || (routeId !== root && !routeId.startsWith(`${root}/`))) return null
  return { id, task: routeId.slice(root.length + 1).split('/', 1)[0] ?? '' }
}

/** Build an app-relative project URL from a raw ID and a trusted task path (empty for overview). */
export function projectPath(id: string, task = ''): string {
  return `/projects/${encodeURIComponent(id)}${task ? `/${task}` : ''}`
}
