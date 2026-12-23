import { routePage } from './prepare-app'
import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test('model allowance pauses preserve partial availability and support per-model and bulk recovery', async ({
  page,
}) => {
  await prepareApp(page)
  const startedAt = Date.parse('2030-01-01T12:00:00Z')
  await page.clock.install({ time: new Date(startedAt) })
  await page.setViewportSize({ width: 1440, height: 1000 })
  let fixtureNow = startedAt
  const encodedModel = 'org/model+ a?b'
  const pauses: Record<string, Record<string, number>> = {
    partial: { [encodedModel]: startedAt + 3_600_000, second: startedAt + 3_600_000, expiring: startedAt + 30_000 },
    guarded: { guarded: startedAt + 3_600_000 },
  }
  const upstreamModels = (id: string) =>
    (id === 'partial' ? [encodedModel, 'second', 'expiring', 'ready'] : ['guarded']).map((modelId) => ({
      id: modelId,
      name: modelId,
      available: true,
      route_purposes: ['inference'],
      source_kind: 'discovered',
      snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
      selection_policy: 'auto',
      specification: {},
      revision: 1,
    }))
  const activePauses = (id: string) =>
    Object.fromEntries(Object.entries(pauses[id]).filter(([, until]) => until > fixtureNow))
  const provider = (id: string) => ({
    id,
    name: id === 'partial' ? 'Partial provider' : 'Guarded provider',
    vendor: 'openai',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://fixture.invalid/v1',
    proxy_mode: 'none',
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: '2030-01-01T00:00:00Z',
    updated_at: '2030-01-01T00:00:00Z',
    model_allowance_suspension:
      Object.keys(activePauses(id)).length > 0 ? (id === 'partial' ? 'partial' : 'all') : null,
    allowance_suspension:
      id === 'guarded'
        ? { suspended_at: '2030-01-01T00:00:00Z', triggered_keys: ['weekly'], earliest_reset_at: null }
        : null,
  })
  const writes: Array<{ provider: string; model: string | null; query: string }> = []
  let failNextWrite = true
  let newerEvidence = true
  const pendingWrite = Promise.withResolvers<void>()
  await page.route('**/api/v1/**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const path = url.pathname.replace('/api/v1', '')
    if (path === '/providers') {
      await route.fulfill({ json: { data: routePage(['partial', 'guarded'].map(provider)) } })
    } else if (path === '/models') {
      await route.fulfill({ json: { data: { items: [], total: 0 } } })
    } else if (/^\/providers\/[^/]+\/models$/.test(path)) {
      const id = path.split('/')[2]
      await route.fulfill({
        json: { data: { ...routePage(upstreamModels(id)), allowance_suspensions: activePauses(id) } },
      })
    } else if (path.endsWith('/models/sync-state')) {
      await route.fulfill({
        json: {
          data: {
            automatic_sync: false,
            in_progress: false,
            last_check: null,
            has_successful_sync: true,
            pause_reason: null,
          },
        },
      })
    } else if (
      (path.endsWith('/model-allowance-suspension') &&
        request.method() === 'DELETE' &&
        url.searchParams.has('model_id')) ||
      (path.endsWith('/models/actions/unpause-all') && request.method() === 'POST')
    ) {
      const id = path.split('/')[2]
      const modelId = url.searchParams.get('model_id')
      writes.push({ provider: id, model: modelId, query: url.search })
      if (failNextWrite) {
        failNextWrite = false
        await route.fulfill({
          status: 400,
          json: { code: 'HTTP_400', message: 'Fixture resume failure', commit_state: 'none', retryable: false },
        })
        return
      }
      if (modelId !== null) {
        await pendingWrite.promise
        if (newerEvidence) {
          newerEvidence = false
          pauses[id][modelId] += 1000
        } else delete pauses[id][modelId]
      } else pauses[id] = {}
      await route.fulfill({ status: 204 })
    } else await route.fallback()
  })

  await page.goto('/providers')
  const partialStatus = page.getByRole('status').filter({ hasText: 'Some model allowances paused' })
  await expect(partialStatus).toBeVisible()
  const allPaused = page.getByText('Model allowance paused', { exact: true }).filter({ visible: true })
  await expect(allPaused).toBeVisible()
  await page.setViewportSize({ width: 320, height: 900 })
  await expect(partialStatus).toBeVisible()
  await page.setViewportSize({ width: 1440, height: 1000 })

  await page.goto('/providers/partial?view=models')
  await expect(page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })).toContainText(
    'Some model allowances paused',
  )
  const table = page.getByRole('table', { name: 'Models from this provider' })
  const pausedRow = table.getByRole('row').filter({ hasText: encodedModel })
  const secondRow = table.getByRole('row').filter({ hasText: 'second' })
  const expiringRow = table.getByRole('row').filter({ hasText: 'expiring' })
  await expect(
    table.getByRole('row').filter({ hasText: 'ready' }).getByText('Available', { exact: true }),
  ).toBeVisible()
  await expect(pausedRow).toContainText('Paused until')
  await pausedRow.getByRole('button', { name: 'Resume model', exact: true }).click()
  await expect(page.locator('[data-sonner-toast]').getByText('Request failed', { exact: true })).toBeVisible()
  await expect(page.getByText('Fixture resume failure')).toHaveCount(0)
  await expect(pausedRow.getByRole('button', { name: 'Resume model', exact: true })).toBeEnabled()
  await pausedRow.getByRole('button', { name: 'Resume model', exact: true }).click()
  await expect(pausedRow.getByRole('button', { name: 'Resume model', exact: true })).toBeDisabled()
  await expect(secondRow.getByRole('button', { name: 'Resume model', exact: true })).toBeDisabled()
  pendingWrite.resolve()
  await expect(page.getByText('New quota limits are keeping one or more models paused.', { exact: true })).toBeVisible()
  await pausedRow.getByRole('button', { name: 'Resume model', exact: true }).click()
  await expect(pausedRow.getByRole('button', { name: 'Resume model', exact: true })).toHaveCount(0)
  await expect(pausedRow.getByText('Available', { exact: true })).toBeVisible()
  await expect(secondRow).toContainText('Model allowance paused')
  expect(writes.map((write) => write.model)).toEqual([encodedModel, encodedModel, encodedModel])
  expect(writes[1].query).toBe(`?model_id=${encodeURIComponent(encodedModel)}`)

  // Deadline and automatic reads must not leave a stale pause or issue an implicit resume write.
  await expect(expiringRow.getByRole('button', { name: 'Resume model', exact: true })).toBeVisible()
  fixtureNow += 30_001
  await page.clock.fastForward(30_001)
  await expect(expiringRow.getByRole('button', { name: 'Resume model', exact: true })).toHaveCount(0)
  await expect(secondRow.getByRole('button', { name: 'Resume model', exact: true })).toBeVisible()
  expect(writes).toHaveLength(3)

  await page.setViewportSize({ width: 320, height: 900 })
  await page.goto('/providers')
  await page.getByRole('button', { name: 'More actions for Partial provider', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Resume all paused models', exact: true }).click()
  await expect(partialStatus).toHaveCount(0)
  await page.getByRole('button', { name: 'More actions for Guarded provider', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Resume all paused models', exact: true }).click()
  await expect(allPaused).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Allowance paused', exact: true })).toBeVisible()
  expect(writes.slice(3).map(({ provider: id, model }) => [id, model])).toEqual([
    ['partial', null],
    ['guarded', null],
  ])
  await page.goto('/providers/guarded?view=models')
  await expect(page.getByRole('button', { name: 'Allowance paused', exact: true })).toBeVisible()
  await expect(allPaused).toHaveCount(0)
})
