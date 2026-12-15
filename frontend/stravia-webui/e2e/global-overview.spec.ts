import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.addInitScript(() =>
    localStorage.setItem('stravia:projects:recent', JSON.stringify({ version: 1, state: ['p1'] })),
  )
})

test('global cost, activity and project ranking cover every project independently of the recent workspace', async ({
  page,
}) => {
  await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
  await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: [] } }))
  const currency = { kind: 'usd', symbol: '$' }
  const money = (amount: string) => ({ amount, known_count: 1, unknown_count: 0 })
  const projects = Array.from({ length: 9 }, (_, index) => ({
    project_id: 'p' + (index + 1),
    project_name: 'Team ' + (index + 1),
    request_count: index + 1,
    cost: money('1.25'),
    billing: money('9.50'),
    currency,
  }))
  await page.route('**/api/v1/stats/**', async (route) => {
    const url = new URL(route.request().url())
    if (url.searchParams.has('project_ids') || url.searchParams.has('project_id')) return route.fulfill({ status: 400 })
    const data = url.pathname.endsWith('/projects')
      ? projects
      : url.pathname.endsWith('/series')
        ? [
            {
              bucket_start: Number(url.searchParams.get('start_at')),
              bucket_ms: 3600000,
              total_input_tokens: 123,
              total_output_tokens: 4,
              request_count: 45,
            },
          ]
        : url.pathname.endsWith('/overview')
          ? {
              total_requests: 45,
              failed_request_count: 3,
              upstream_error_count: 5,
              actual_cost: money('11.25'),
              billing: money('85.50'),
              currency,
            }
          : []
    await route.fulfill({ json: { data } })
  })
  const workers = page.waitForResponse('**/api/v1/workers')
  await page.goto('/admin')
  const main = page.getByRole('main')
  await expect(main).toContainText('$11.25', { timeout: 15000 })
  await expect(main).not.toContainText('$85.50')
  await workers
  await expect(main.getByRole('region', { name: 'Workers' })).toHaveCount(0)
  await expect(main.getByLabel(/127 tokens$/)).toBeVisible()
  const ranking = main.getByRole('region', { name: 'Projects by requests' })
  await expect(ranking).toContainText('Top 8 of 9')
  await expect(ranking.getByRole('link').first()).toHaveAttribute('href', '/projects/p9')
  await expect(ranking).not.toContainText('Team 1')
  await ranking.getByRole('button', { name: 'View all 9' }).click()
  await expect(ranking.getByRole('link', { name: 'Team 1' })).toHaveAttribute('href', '/projects/p1')
})

test('a repeated connection issue keeps each affected provider reachable without duplicating the reason', async ({
  page,
}) => {
  const data = ['East', 'West', 'North'].map((name) => ({
    id: name.toLowerCase(),
    name,
    is_enabled: true,
    credential_status: name === 'North' ? 'valid' : 'invalid',
  }))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data } }))
  await page.setViewportSize({ width: 320, height: 700 })
  await page.goto('/admin')
  const issues = page.getByRole('region', { name: 'Provider connection issues' })
  await expect(issues).toContainText('Affected connections: 2')
  await expect(issues.getByText('Credential invalid', { exact: true })).toHaveCount(1)
  await expect(issues).not.toContainText('North')
  for (const name of ['East', 'West']) {
    await expect(issues.getByRole('link', { name: new RegExp(name) })).toHaveAttribute(
      'href',
      `/admin/providers/${name.toLowerCase()}?view=connection`,
    )
  }
})

test('resource errors stay independent, recover on retry, and open the affected provider, worker or requests', async ({
  page,
}) => {
  await page.addInitScript(() => {
    localStorage.setItem('stravia-experimental-features', 'true')
    localStorage.setItem(
      'stravia:logs:workspace-v1',
      JSON.stringify({ version: 1, state: { projectFilter: 'p1', clientErrorTypeFilter: 'rejected' } }),
    )
  })
  await page.route('**/api/v1/workers', (route) =>
    route.fulfill({
      json: { data: [{ id: 'edge', name: 'Edge', admin_state: 'active', connection_state: 'offline' }] },
    }),
  )
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({ json: { data: [{ id: 'bad', name: 'Echo', is_enabled: true, credential_status: 'invalid' }] } }),
  )
  let unavailable = true
  await page.route('**/api/v1/provider-allowances', (route) =>
    unavailable
      ? route.fulfill({ status: 503 })
      : route.fulfill({
          json: {
            data: [
              {
                provider_id: 'low',
                provider_name: 'Alpha',
                snapshot: {
                  status: 'fresh',
                  allowances: [{ condition: 'tight', forecast: { status: 'unknown' } }],
                  models: [],
                },
              },
              {
                provider_id: 'old',
                provider_name: 'Bravo',
                snapshot: { status: 'stale', allowances: [{ condition: 'normal' }], models: [] },
              },
            ],
          },
        }),
  )
  let range: URLSearchParams
  await page.route('**/api/v1/stats/overview**', (route) => {
    range = new URL(route.request().url()).searchParams
    return route.fulfill({ json: { data: { total_requests: 9, failed_request_count: 3, upstream_error_count: 5 } } })
  })
  await page.route('**/api/v1/observations/client-errors**', (route) =>
    route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null, snapshot_sequence: 0 } } }),
  )
  await page.goto('/admin')
  const main = page.getByRole('main')
  const allowances = main.getByRole('region', { name: 'Allowance overview' })
  await expect(allowances).toContainText('Unavailable', { timeout: 15000 })
  await expect(main.getByRole('link', { name: /Edge.*Offline/ })).toHaveAttribute('href', '/admin/workers/edge')
  await expect(main.getByRole('link', { name: /Echo.*Credential invalid/ })).toHaveAttribute(
    'href',
    '/admin/providers/bad?view=connection',
  )
  unavailable = false
  await allowances.getByRole('button', { name: 'Retry' }).click()
  await expect(allowances.getByRole('link', { name: /Alpha.*Tight/ })).toHaveAttribute(
    'href',
    '/admin/providers/allowances?provider=low',
  )
  await expect(allowances.getByRole('link', { name: /Bravo.*Stale/ })).toHaveAttribute(
    'href',
    '/admin/providers/allowances?provider=old',
  )
  await expect(allowances).not.toContainText('Normal')
  await expect(main.getByRole('link', { name: /Upstream errors.*5/ })).toHaveAttribute('href', /tab=upstream-errors/)
  const request = page.waitForRequest('**/api/v1/observations/client-errors?**')
  await main.getByRole('link', { name: /Failed requests.*3/ }).click()
  const query = new URL((await request).url()).searchParams
  expect(query.get('project_id')).toBeNull()
  expect(query.get('type')).toBe('failed')
  expect(query.get('start_at')).toBe(range!.get('start_at'))
  expect(query.get('end_at')).toBe(range!.get('end_at'))
})
