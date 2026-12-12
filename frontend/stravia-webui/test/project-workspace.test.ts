import { expect, test } from 'bun:test'
import { canDeleteProject, projectRoute, projectPath, workspaceProject } from '../src/lib/project-workspace'

test('an in-flight response can only supply the project its tab is displaying', () => {
  const first = projectRoute('/projects/[id]', 'first')
  const second = projectRoute('/projects/[id]', 'second')
  expect(workspaceProject(first, { id: 'first', name: 'Alpha' })?.name).toBe('Alpha')
  expect(workspaceProject(second, { id: 'first', name: 'Alpha' })).toBeUndefined()
  expect(workspaceProject(second, { id: 'second', name: 'Beta' })?.name).toBe('Beta')
  expect(workspaceProject(null, { id: 'second' })).toBeUndefined()
})

test('only non-default projects with no keys can offer deletion', () => {
  expect(canDeleteProject({ is_default: true, api_key_count: 0 })).toBe(false)
  expect(canDeleteProject({ is_default: false, api_key_count: 1 })).toBe(false)
  expect(canDeleteProject({ is_default: false, api_key_count: 0 })).toBe(true)
})

test('only project task routes select a project, even when other pages carry the same id', () => {
  expect(projectRoute('/projects/[id]', 'team')).toEqual({ id: 'team', task: '' })
  expect(projectRoute('/projects/[id]/features/search', 'other')).toEqual({ id: 'other', task: 'features' })
  for (const route of [
    '/projects',
    '/admin/projects/[id]',
    '/providers/[id]',
    '/login',
    '/setup',
    '/[...path]',
    null,
  ]) {
    expect(projectRoute(route, 'team')).toBeNull()
  }
  expect(projectRoute('/projects/[id]', undefined)).toBeNull()
  expect(projectPath('team #2', 'features')).toBe('/projects/team%20%232/features')
})
