import type { Project } from './types'
import { readViewState, writeViewState } from './view-state-storage'

/** Search all visible names, descriptions and technical IDs. */
export function projectSearchText(project: Project): string {
  return `${project.name} ${project.description} ${project.id}`
}

const recentKey = 'stravia:projects:recent'
const recentLimit = 5

/** Most recent first. Only use after checking against the current accessible list. */
export function recentProjectIds(): string[] {
  return (
    readViewState(recentKey, (value) =>
      Array.isArray(value)
        ? value.filter((id): id is string => typeof id === 'string' && !!id).slice(0, recentLimit)
        : undefined,
    ) ?? []
  )
}

/** Remember resolved visits only. Setup clears any visits from a previous installation. */
export function rememberProject(id: string | null): void {
  const recent = recentProjectIds()
  if (recent[0] === id) return
  writeViewState(recentKey, id ? [id, ...recent.filter((item) => item !== id)].slice(0, recentLimit) : [])
}
