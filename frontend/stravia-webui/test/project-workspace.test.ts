import { expect, test } from 'bun:test'
import BlocksIcon from '@lucide/svelte/icons/blocks'
import BookIcon from '@lucide/svelte/icons/book'
import { projectNavigation } from '../src/lib/project-navigation'
import { bookmarkDestination, projectTaskSearch } from '../src/lib/workspace-bookmarks'
import { canDeleteProject, projectRoute, projectPath, workspaceProject } from '../src/lib/project-workspace'

test('project switches keep a complete time window and portable task, never the old object or filter', () => {
  const selection = new URLSearchParams(
    'tab=client-errors&start_at=0&end_at=900000&interaction=a&api_key_id=b&project_id=old',
  )
  expect(projectTaskSearch('logs', selection)).toBe('?tab=client-errors&start_at=0&end_at=900000')
  expect(projectTaskSearch('stats', selection)).toBe('?start_at=0&end_at=900000')
  expect(projectTaskSearch('api-keys', selection)).toBe('')
  expect(projectTaskSearch('logs', new URLSearchParams('tab=platform-errors&duration_ms=3600000&worker=w'))).toBe(
    '?duration_ms=3600000',
  )
  for (const query of ['start_at=&end_at=1', 'start_at=2&end_at=1', 'start_at=10&duration_ms=500', 'duration_ms=1.5']) {
    expect(projectTaskSearch('stats', new URLSearchParams(query))).toBe('')
  }
  expect(projectTaskSearch('chat', new URLSearchParams('view=history&conversation=c'))).toBe('?view=history')
  expect(projectTaskSearch('connect', new URLSearchParams('tab=mcp&key_id=k'))).toBe('')
  expect(projectTaskSearch('connect', new URLSearchParams('tab=stravia-cli&key_id=k'))).toBe('?tab=stravia-cli')
})

test('project tabs use their own sidebar icon or fall back to the features icon', () => {
  const nav = projectNavigation({ id: 'team', task: 'features' }, 'docs', [
    { view: 'docs', label: () => 'Docs', icon: BookIcon },
    { view: 'reports', label: () => 'Reports' },
  ])
  expect(nav.active.icon).toBe(BookIcon)
  expect(nav.groups.flatMap((group) => group.items).find((item) => item.featureView === 'reports')?.icon).toBe(
    BlocksIcon,
  )
})

test('feature bookmarks wait for extension eligibility even when the project segment is percent-encoded', () => {
  const url = new URL('https://example.org/projects/%74eam/features?view=report')
  const route = { id: 'team', task: 'features' }
  expect(bookmarkDestination(url, route, undefined)).toBeNull()
  expect(bookmarkDestination(url, route, [])).toBe('/projects/team')
  expect(bookmarkDestination(url, route, [{ view: 'report' }])).toBeUndefined()
  url.pathname += '/web-search'
  expect(bookmarkDestination(url, route, undefined)).toBeUndefined()
})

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
