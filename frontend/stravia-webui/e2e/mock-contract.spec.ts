import { expect, test } from '@playwright/test'
import { checkMock } from './mock-contract'
import { prepareApp } from './prepare-app'

const json = (body: unknown) => () => Promise.resolve(body)

test('default project list and detail expose the same feature overrides', async ({ page }) => {
  await prepareApp(page)
  const origin = 'http://127.0.0.1:4173'
  await page.route(`${origin}/`, (route) => route.fulfill({ contentType: 'text/html', body: '<main></main>' }))
  await page.goto(`${origin}/`)
  const [list, detail] = await page.evaluate(() =>
    Promise.all(['/api/v1/projects', '/api/v1/projects/default'].map(async (path) => (await fetch(path)).json())),
  )
  expect(detail.data.feature_overrides).toEqual({})
  expect(list.data.items).toEqual([detail.data])
})

test('OpenAPI mock routes distinguish methods, path parameters and non-SDK requests', async () => {
  await checkMock('GET', '/projects/team', json({ data: { id: 'team', name: 'Team' } }))
  await checkMock('GET', '/observations/interactions/example/live')
  await checkMock('GET', '/auth/state')
  await expect(checkMock('GET', '/projects/team/unknown')).rejects.toThrow('Unknown OpenAPI mock route')
  await expect(checkMock('POST', '/projects/team')).rejects.toThrow('Unknown OpenAPI mock route')
})

test('OpenAPI mock responses reject malformed pages and project fields', async () => {
  await checkMock('GET', '/projects', json({ data: { items: [], total: 0 } }))
  await expect(checkMock('GET', '/projects', json({ data: [] }))).rejects.toThrow('data')
  await expect(checkMock('GET', '/providers', json({ data: { items: [], total: '0' } }))).rejects.toThrow('data.total')
  await expect(checkMock('GET', '/projects', json({ data: { items: [{ id: 'team' }], total: 1 } }))).rejects.toThrow(
    'project.id/name',
  )
  await expect(
    checkMock('GET', '/projects/team', json({ data: { id: 'team', name: 'Team', feature_overrides: [] } })),
  ).rejects.toThrow('project.feature_overrides')
})
