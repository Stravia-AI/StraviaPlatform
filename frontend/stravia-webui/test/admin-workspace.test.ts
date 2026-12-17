import { expect, test } from 'bun:test'
import { adminPath, adminResource, projectReturn } from '../src/lib/admin-workspace'
import { bookmarkDestination } from '../src/lib/workspace-bookmarks'

test('global deep links keep resource IDs, views and anchors and do not alias project or account tasks', () => {
  expect(adminPath('providers/a%2Fb?view=cost#usage')).toBe('/admin/providers/a%2Fb?view=cost#usage')
  expect(adminResource('/admin/providers/a%2Fb')).toBe('/providers/a%2Fb')
  expect(adminResource('/admin/allowances')).toBe('/allowances')
  expect(adminResource('/admin/providers/allowances')).toBe('/allowances')
  expect(adminResource('/admin/workers/worker-a')).toBe('/workers/worker-a')
  for (const path of [
    '/admin/projects/team/chat',
    '/admin/connect',
    '/admin/account',
    '/admin/login',
    '/administer/models',
  ]) {
    expect(adminResource(path)).toBeUndefined()
  }
})

test('old allowance bookmarks keep the focused provider and anchor without redirecting the new page', () => {
  const suffix = '?provider=team%2Falpha#weekly'
  const canonical = '/admin/allowances' + suffix
  for (const path of ['/allowances', '/admin/providers/allowances']) {
    const bookmark = new URL(path + suffix, 'https://example.org')
    expect(bookmarkDestination(bookmark, null, undefined)).toBe(canonical)
  }
  expect(bookmarkDestination(new URL(canonical, 'https://example.org'), null, undefined)).toBeUndefined()
})

test('return to the originating task including its selection, never to another tab or a global resource', () => {
  const url = (path: string) => new URL(path, 'https://example.org')
  const source = '/projects/alpha/logs?range=hour#latest'
  expect(projectReturn(url(source), undefined)).toBe(source)
  expect(projectReturn(url('/admin/models/new'), source)).toBe(source)
  expect(projectReturn(url('/admin/projects/beta'), undefined)).toBeUndefined()
  expect(projectReturn(url('/projects/beta/connect'), source)).toBe('/projects/beta/connect')
  expect(projectReturn(url('/login'), source)).toBeUndefined()
})
