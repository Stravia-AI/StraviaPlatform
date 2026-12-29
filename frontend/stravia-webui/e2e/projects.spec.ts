import { emptyStats } from './stats-fixtures'
import { expect, test, type Page } from '@playwright/test'

import { prepareApp, routePage, projectCapabilitiesFixture } from './prepare-app'
import { exerciseRuleDismissal, exerciseRuleSave } from './custom-rule-editor'

const modelId = '4d93a8ac-0d1f-4891-8780-55c2f566c084'
const secondModelId = 'd414f418-547e-4269-b917-fec9a10c39bb'
const modelName = 'gpt-5.6-sol'
const secondModelName = 'gpt-5.6-luna'

const project = {
  id: 'team',
  name: 'Team',
  description: '',
  is_default: false,
  is_enabled: true,
  rpm_limit: null,
  allow_all_models: true,
  model_ids: [] as string[],
  feature_overrides: {},
  api_key_count: 0,
  created_at: '2026-08-17T00:00:00Z',
  updated_at: '2026-08-17T00:00:00Z',
}

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.route('**/api/v1/projects/*/capabilities', (route) => route.fulfill({ json: { data: effective } }))
  await page.route('**/api/v1/projects/team', (route) => route.fulfill({ json: { data: project } }))
})

test('overview returns from global setup and offers only the next missing resource', async ({ page }) => {
  let haveProvider = false
  let haveModel = false
  let haveKey = false
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: { data: routePage(haveProvider ? [{ id: 'local', name: 'Local', is_enabled: true }] : []) },
    }),
  )
  await page.route('**/api/v1/projects/default/models', (route) =>
    route.fulfill({
      json: { data: haveModel ? [{ id: modelId, model_id: modelName, purpose: 'inference', is_enabled: true }] : [] },
    }),
  )
  await page.route('**/api/v1/api-keys?project_id=default', (route) =>
    route.fulfill({
      json: {
        data: {
          items: haveKey ? [{ id: 'ready', project_id: 'default', is_enabled: true }] : [],
          total: haveKey ? 1 : 0,
        },
      },
    }),
  )
  await page.goto('/projects/default')
  const step = page.getByRole('region', { name: 'Get started' })
  await step.getByRole('link', { name: 'Connect a provider' }).click()
  await expect(page).toHaveURL('/admin/providers')
  haveProvider = true
  await page.getByRole('link', { name: 'Project workspace' }).click()
  await expect(page).toHaveURL('/projects/default')
  await expect(step.getByRole('link')).toHaveAttribute('href', '/admin/models')
  haveModel = true
  await page.reload()
  await expect(step.getByRole('link')).toHaveAttribute('href', '/projects/default/api-keys')
  haveKey = true
  await page.reload()
  await expect(step.getByRole('link')).toHaveAttribute('href', '/projects/default/connect')
  await expect(page.getByText('No usage recorded in this time range.')).toBeVisible()
  await expect(page.getByRole('main')).not.toContainText('100%')
})

test('project overview requests and links advance with the open usage bucket', async ({ page }) => {
  const now = Date.UTC(2026, 7, 1, 12, 1)
  await page.clock.install({ time: now })
  await page.goto('/projects/team')
  const usage = page.getByRole('main').getByRole('link', { name: 'Usage', exact: true })
  const end = Date.UTC(2026, 7, 1, 12, 15)
  const href = (until: number) => '/projects/team/stats?start_at=' + (until - 86_400_000) + '&end_at=' + until
  await expect(usage).toHaveAttribute('href', href(end))
  const next = end + 900_000
  const updated = page.waitForRequest((request) => {
    const url = new URL(request.url())
    return url.pathname.endsWith('/stats/overview') && url.searchParams.get('end_at') === String(next)
  })
  await page.clock.fastForward(900_000)
  expect(new URL((await updated).url()).searchParams.get('project_ids')).toBe('team')
  await expect(usage).toHaveAttribute('href', href(next))
})

test('overview separates billed usage from cost, keeps partial data and switches every panel together', async ({
  page,
}) => {
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: [project, beta], total: 2 } } }),
  )
  await page.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
  await page.route('**/api/v1/projects/team', (route) =>
    route.fulfill({ json: { data: { ...project, spend_limit: '30', spend: { spent: '17' }, spend_available: '13' } } }),
  )
  let fail = true
  await page.route('**/api/v1/stats/**', (route) => {
    const url = new URL(route.request().url())
    if (url.searchParams.get('project_ids') !== 'team') return route.fallback()
    if (url.pathname.endsWith('/series') && fail)
      return route.fulfill({ status: 503, json: { message: 'Unavailable' } })
    const data = url.pathname.endsWith('/overview')
      ? {
          ...emptyStats.overview,
          total_requests: 6,
          terminal_request_count: 4,
          failed_request_count: 1,
          total_input_tokens: 46,
          total_output_tokens: null,
          total_cache_read_tokens: 54,
          total_cache_write_tokens: 11,
          currency: { kind: 'usd', symbol: '$' },
          billing: { amount: '7', known_count: 3, unknown_count: 1 },
          actual_cost: { amount: '19', known_count: 4, unknown_count: 0 },
        }
      : url.pathname.endsWith('/models')
        ? [{ ...emptyStats.model, model_id: 'private', model: 'Team model', request_count: 6 }]
        : [
            {
              ...emptyStats.series,
              bucket_start: Number(url.searchParams.get('start_at')),
              bucket_ms: 900000,
              request_count: 6,
              total_input_tokens: 46,
              total_output_tokens: 1,
              total_cache_read_tokens: 54,
              total_cache_write_tokens: 11,
            },
          ]
    return route.fulfill({ json: { data } })
  })
  await page.route('**/api/v1/observations/client-error-groups?**', (route) => {
    const url = new URL(route.request().url())
    if (url.searchParams.get('project_id') !== 'team') return route.fallback()
    const data = {
      total: 1,
      items: [
        {
          route_id: 'private',
          type: 'failed',
          count: 1,
          started_at: Date.now(),
          model_display_name: 'Team failure',
          model: null,
          code: null,
          status_code: 429,
        },
      ],
    }
    return route.fulfill({ json: { data } })
  })
  await page.goto('/projects/team')
  const main = page.getByRole('main')
  for (const value of ['≥$7.00', '$30.00', '$13.00', '75%', 'Team model', 'Team failure'])
    await expect(main).toContainText(value)
  await expect(main).not.toContainText('$19.00')
  await expect(main.getByRole('link', { name: /Team failure.*Rate limited/ })).toHaveAttribute(
    'href',
    /\/projects\/team\/logs\?.*tab=client-errors&type=failed&model=private/,
  )
  const modelLink = main.getByRole('link', { name: /Team model/ })
  await expect(modelLink).toHaveAttribute('href', /\/projects\/team\/logs\?.*model=private/)
  const filtered = page.waitForRequest((request) => {
    const url = new URL(request.url())
    return url.pathname.endsWith('/observations/interactions') && url.searchParams.get('model') === 'private'
  })
  await modelLink.click()
  const query = new URL((await filtered).url()).searchParams
  expect(query.get('project_id')).toBe('team')
  expect(query.get('start_at')).toBe(new URL(page.url()).searchParams.get('start_at'))
  await page.goBack()
  const retry = main.getByRole('region', { name: 'Traffic trend' }).getByRole('button', { name: 'Retry' })
  await expect(retry).toBeVisible()
  fail = false
  await retry.click()
  await main.getByRole('tab', { name: 'Tokens' }).click()
  const trend = main.getByRole('region', { name: 'Traffic trend' })
  await expect(trend.locator('strong')).toHaveText(['100'])
  const tokens = trend.getByRole('slider', { name: 'Tokens' })
  await tokens.hover({ position: { x: 1, y: 40 } })
  await expect(tokens.locator('.hint')).toContainText('Token: 101')
  await page.getByRole('button', { name: 'Switch project: Team' }).click()
  await page.getByRole('searchbox', { name: 'Search projects' }).fill('beta')
  await page.getByRole('link', { name: 'Beta', exact: true }).click()
  await expect(main).toContainText('No usage recorded in this time range.')
  await expect(main).not.toContainText(/Team|75%|\$7.00/)
})

test('overview opens a repeated rejection in the same project, model and time window', async ({ page }) => {
  let window: URLSearchParams
  await page.route('**/api/v1/observations/client-error-groups?**', (route) => {
    window = new URL(route.request().url()).searchParams
    return route.fulfill({
      json: {
        data: {
          total: 12,
          items: [
            {
              type: 'rejected',
              route_id: modelId,
              model_display_name: 'Smol',
              model: null,
              count: 12,
              started_at: Number(window.get('start_at')) + 60_000,
              code: 'invalid_request',
              status_code: 400,
            },
          ],
        },
      },
    })
  })
  await page.goto('/projects/team')
  const issues = page.getByRole('region', { name: 'Recent request issues' })
  const entry = issues.getByRole('link', { name: /Smol.*Invalid request.*12/ })
  await expect(entry).toBeVisible()
  const opened = page.waitForRequest('**/api/v1/observations/client-errors?**')
  await entry.click()
  const query = new URL((await opened).url()).searchParams
  expect(query.get('type')).toBe('rejected')
  expect(query.get('model')).toBe(modelId)
  expect(query.get('project_id')).toBe('team')
  expect(query.get('start_at')).toBe(window!.get('start_at'))
  expect(query.get('end_at')).toBe(window!.get('end_at'))
})

test('overview ranks models against all requests and keeps hidden models reachable on mobile', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 720 })
  const data = Array.from({ length: 6 }, (_, index) => ({
    ...emptyStats.model,
    model_id: 'model-' + index,
    model: 'Route ' + index,
    request_count: index === 5 ? 15 : 1,
  }))
  await page.route('**/api/v1/stats/models**', (route) => route.fulfill({ json: { data } }))
  await page.route('**/api/v1/stats/overview**', (route) =>
    route.fulfill({ json: { data: { ...emptyStats.overview, total_requests: 20, avg_first_token_ms: 450 } } }),
  )
  await page.goto('/projects/team')
  const main = page.getByRole('main')
  await expect(main).toContainText('450 ms')
  const ranking = main.getByRole('region', { name: 'Requests by model' })
  await expect(ranking.getByRole('listitem').first()).toContainText('75%')
  await expect(ranking.getByRole('link').first()).toHaveAccessibleName('Route 5')
  await expect(ranking.getByRole('link').first()).toHaveAccessibleDescription(/75%/)
  await expect(ranking.getByRole('link', { name: 'Route 4' })).toHaveCount(0)
  await ranking.getByRole('button', { name: 'View all 6' }).click()
  await expect(ranking.getByRole('link', { name: 'Route 4' })).toHaveAttribute('href', /model=model-4/)
  expect(await main.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
})

test('each tab restores its own project, task, and navigation across reload and history', async ({ page, context }) => {
  const other = await context.newPage()
  await prepareApp(other)
  await other.route('**/api/v1/projects/*/capabilities', (route) => route.fulfill({ json: { data: effective } }))
  await other.route('**/api/v1/projects/beta', (route) =>
    route.fulfill({ json: { data: { ...project, id: 'beta', name: 'Beta' } } }),
  )
  await page.goto('/projects/team')
  await other.goto('/projects/beta')
  const breadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const active = navigation.locator('a[aria-current="page"]')
  await expect(breadcrumb).toContainText('Team')
  await expect(other.getByRole('navigation', { name: 'Breadcrumb' })).toContainText('Beta')
  await expect(other.getByRole('heading', { level: 1 })).toHaveText('Beta')
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await navigation.getByRole('link', { name: 'API Keys' }).click()
  await expect(active).toHaveAccessibleName('API Keys')
  await expect(breadcrumb).toContainText('API Keys')
  await page.reload()
  await expect(active).toHaveAccessibleName('API Keys')
  await expect(breadcrumb).toContainText('Team')
  await page.goBack()
  await expect(active).toHaveAttribute('href', '/projects/team')
  await page.goForward()
  await expect(active).toHaveAccessibleName('API Keys')
  await other.reload()
  await expect(other.getByRole('heading', { level: 1 })).toHaveText('Beta')
  await page.setViewportSize({ width: 320, height: 680 })
  const trigger = page.getByRole('button', { name: 'Open navigation' })
  await trigger.click()
  await expect(active).toHaveAccessibleName('API Keys')
  await expect(navigation.getByRole('button', { name: /Switch project/ })).toHaveCount(0)
  await navigation.locator('a[href="/projects/team"]').click()
  await expect(trigger).toBeFocused()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Team')
})

test('project request windows are tab-local and switching carries time but not the source model', async ({
  page,
  context,
}) => {
  const other = await context.newPage()
  await prepareApp(other)
  for (const tab of [page, other]) {
    await tab.route('**/api/v1/projects', (route) =>
      route.fulfill({ json: { data: { items: [project, beta], total: 2 } } }),
    )
    await tab.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
  }
  const end = Math.floor(Date.now() / 60_000) * 60_000 - 60_000
  const start = end - 600_000
  const range = `tab=client-errors&start_at=${start}&end_at=${end}`
  const errors = '**/api/v1/observations/client-errors?**'
  const initial = page.waitForRequest(errors)
  await page.goto(`/projects/team/logs?${range}&model=${modelId}`)
  expect(new URL((await initial).url()).searchParams.get('model')).toBe(modelId)
  const betaRange = `tab=client-errors&start_at=${start - 600_000}&end_at=${start}`
  const otherInitial = other.waitForRequest(errors)
  await other.goto(`/projects/beta/logs?${betaRange}`)
  expect(new URL((await otherInitial).url()).searchParams.get('end_at')).toBe(String(start))
  await page.getByRole('button', { name: 'Switch project: Team' }).click()
  const target = page.getByRole('link', { name: 'Beta', exact: true })
  await expect(target).toHaveAttribute('href', `/projects/beta/logs?${range}`)
  const switched = page.waitForRequest((request) => {
    const url = new URL(request.url())
    return url.pathname.endsWith('/observations/client-errors') && url.searchParams.get('project_id') === 'beta'
  })
  await target.click()
  const query = new URL((await switched).url()).searchParams
  expect(query.get('start_at')).toBe(String(start))
  expect(query.get('end_at')).toBe(String(end))
  expect(query.has('model')).toBe(false)
  const restored = other.waitForRequest(errors)
  await other.reload()
  const restoredQuery = new URL((await restored).url()).searchParams
  expect(restoredQuery.get('project_id')).toBe('beta')
  expect(restoredQuery.get('end_at')).toBe(String(start))
  await expect(page).toHaveURL(`/projects/beta/logs?${range}`)
})

test('global administration retains the originating task across reload and history', async ({ page }) => {
  await page.goto('/projects/team')
  const nav = page.getByRole('navigation', { name: 'Primary navigation' })
  const breadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  await nav.getByRole('link', { name: 'API Keys' }).click()
  await expect(breadcrumb).toContainText('API Keys')
  const source = page.url()
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await nav.getByRole('link', { name: 'Global administration' }).click()
  await expect(page).toHaveURL(/\/admin$/)
  await nav.getByRole('link', { name: 'Models', exact: true }).click()
  await expect(page).toHaveURL(/\/admin\/models$/)
  await expect(nav.getByRole('link', { name: 'Project workspace' })).toHaveAttribute(
    'href',
    new URL(source).pathname + new URL(source).search,
  )
  await page.reload()
  await expect(breadcrumb).toContainText('Global administration')
  await expect(breadcrumb).toContainText('Models')
  await expect(nav.locator('a[aria-current="page"]')).toHaveAccessibleName('Models')
  await expect(nav.getByRole('link', { name: 'Chat', exact: true })).toHaveCount(0)
  await page.setViewportSize({ width: 320, height: 680 })
  const trigger = page.getByRole('button', { name: 'Open navigation' })
  await trigger.click()
  await nav.getByRole('link', { name: 'Project workspace' }).click()
  await expect(page).toHaveURL(source)
  await expect(trigger).toBeFocused()
  await expect(breadcrumb.getByRole('button', { name: 'Switch project: Team' })).toHaveText('API Keys')
  await page.goBack()
  await expect(page).toHaveURL(/\/admin\/models$/)
  await expect(breadcrumb).toHaveText('Models')
})

test('a direct global deep link keeps its scope without inventing a source project', async ({ page }) => {
  await page.goto('/projects/team')
  await page.goto('/admin/models/new')
  await page.reload()
  const breadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  await breadcrumb.getByRole('link', { name: 'Models' }).click()
  await expect(page).toHaveURL(/\/admin\/models$/)
  const nav = page.getByRole('navigation', { name: 'Primary navigation' })
  await nav.getByRole('link', { name: 'Project workspace' }).click()
  await expect(page).toHaveURL(/\/projects$/)
})

test('a late project response cannot replace the next project', async ({ page }) => {
  const slow = { ...project, id: 'slow', name: 'Slow' }
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: [slow, project], total: 2 } } }),
  )
  const gate = Promise.withResolvers<void>()
  await page.route('**/api/v1/projects/slow', async (route) => {
    await gate.promise
    await route.fulfill({ json: { data: slow } })
  })
  const pending = page.waitForRequest('**/api/v1/projects/slow')
  await page.goto('/projects/slow/api-keys')
  await pending
  await page.getByRole('button', { name: 'Switch project: slow' }).click()
  await expect(page.getByRole('dialog').getByRole('link', { name: 'Team', exact: true })).toHaveAttribute(
    'href',
    '/projects/team/api-keys',
  )
  await page.getByRole('link', { name: 'All projects', exact: true }).click()
  await page.getByRole('link', { name: 'Team', exact: true }).click()
  const heading = page.getByRole('heading', { level: 1 })
  await expect(heading).toHaveText('Team')
  const response = page.waitForResponse('**/api/v1/projects/slow')
  gate.resolve()
  await (await response).finished()
  await expect(page.getByRole('navigation', { name: 'Breadcrumb' })).toContainText('Team')
  await expect(heading).toHaveText('Team')
})

const beta = { ...project, id: 'beta', name: 'Beta' }

test('old bookmarks replace their own entry without writing or assuming the most recent project', async ({ page }) => {
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: [project, beta], total: 2 } } }),
  )
  const writes: string[] = []
  page.on('request', (request) => {
    const path = new URL(request.url()).pathname
    if (
      path.startsWith('/api/v1/') &&
      request.method() !== 'GET' &&
      !path.endsWith('/updates/check') &&
      !path.endsWith('/connect-clients/preview')
    )
      writes.push(path)
  })
  await page.goto('/settings?view=advanced#experimental-features')
  await expect(page).toHaveURL('/account#experimental-features')
  await page.goto('/projects/team?view=features')
  await expect(page).toHaveURL('/projects/team/features')
  await page.goto('/connect?tab=code')
  await page.getByRole('link', { name: 'Team', exact: true }).click()
  await expect(page).toHaveURL('/projects/team/connect?tab=code')
  const errors = page.waitForRequest('**/api/v1/observations/client-errors?*')
  await page.goto('/logs?project_id=team&tab=client-errors')
  expect(new URL((await errors).url()).searchParams.get('project_id')).toBe('team')
  await expect(page).toHaveURL('/admin/logs?project_id=team&tab=client-errors')
  await page.goBack()
  await expect(page).toHaveURL('/projects/team/connect?tab=code')
  const usage = page.waitForRequest('**/api/v1/stats/overview?*')
  await page.goto('/stats?project_ids=beta,team')
  expect(new URL((await usage).url()).searchParams.get('project_ids')).toBe('beta,team')
  await page.goto('/projects/team?view=api-keys')
  await expect(page).toHaveURL('/projects/team/api-keys')
  await page.goto('/projects/team?view=unavailable-extension')
  await expect(page).toHaveURL('/projects/team')
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Team')
  expect(writes).toEqual([])
})

test('new chat from an old link requires a choice and project history stays within that choice', async ({ page }) => {
  await page.route('**/api/v1/projects', (route) => route.fulfill({ json: { data: { items: [project], total: 1 } } }))
  await page.goto('/?chat=new')
  await page.getByRole('link', { name: 'Team', exact: true }).click()
  await expect(page).toHaveURL('/projects/team/chat')
  await page.goto('/projects/team/chat?view=history')
  await page.getByRole('main').getByRole('link', { name: 'New conversation', exact: true }).click()
  await expect(page).toHaveURL('/projects/team/chat')
  await page.goto('/projects/team/chat?view=history')
  await page.getByRole('main').getByRole('link', { name: 'Start new conversation', exact: true }).click()
  await expect(page).toHaveURL('/projects/team/chat')
})

test('ordinary launch restores only an accessible last project and explains a stale selection', async ({ page }) => {
  let projects = [project]
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: projects, total: projects.length } } }),
  )
  await page.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
  await page.goto('/')
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Team')
  projects = [beta, project]
  await page.goto('/')
  await expect(page).toHaveURL(/\/projects\/team$/)
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Team')
  await page.goto('/projects/beta')
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Beta')
  projects = [project]
  await page.goto('/')
  await expect(page).toHaveURL(/\/projects(?:\?.*)?$/)
  await expect(page.getByRole('alert')).toContainText('no longer accessible')
  await page.getByRole('link', { name: 'Team', exact: true }).click()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Team')
})

test('launch failure can be retried and an empty list explains how to get access', async ({ page }) => {
  let failed = true
  await page.route('**/api/v1/projects', (route) =>
    failed
      ? route.fulfill({ status: 503, json: { error: 'offline' } })
      : route.fulfill({ json: { data: { items: [], total: 0 } } }),
  )
  await page.goto('/')
  await expect(page.getByText('Could not load projects.')).toBeVisible()
  await expect(page.getByText(/No accessible projects/)).toHaveCount(0)
  failed = false
  await page.getByRole('button', { name: 'Retry' }).click()
  await expect(page.getByText(/No accessible projects/)).toBeVisible()
})

test('a long project name wraps at narrow widths and remains a usable project link', async ({ page }) => {
  const name = 'release-branch'.repeat(6)
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: [{ ...project, name }], total: 1 } } }),
  )
  await page.setViewportSize({ width: 320, height: 780 })
  await page.goto('/projects')
  const link = page.getByRole('main').getByRole('link', { name, exact: true })
  await expect(link).toBeInViewport()
  const box = (await link.boundingBox())!
  expect(box.x + box.width).toBeLessThanOrEqual(320)
  expect(await link.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBe(true)
  await link.press('Enter')
  await expect(page).toHaveURL('/projects/team')
})

test('a failed project refresh keeps cached links available until retry succeeds', async ({ page }) => {
  const pending = Promise.withResolvers<void>()
  let fail = false
  await page.route('**/api/v1/projects', async (route) => {
    await pending.promise
    if (fail) return route.fulfill({ status: 503, json: { error: 'offline' } })
    return route.fulfill({ json: { data: { items: [project], total: 1 } } })
  })
  await page.goto('/projects')
  const main = page.getByRole('main')
  const link = main.getByRole('link', { name: 'Team', exact: true })
  await expect(main.getByRole('status', { name: /Loading/ })).toBeVisible()
  pending.resolve()
  await link.click()
  await expect(page).toHaveURL('/projects/team')
  fail = true
  await page.goBack()
  const retry = main.getByRole('button', { name: 'Retry' })
  await expect(retry).toBeVisible()
  await expect(link).toBeVisible()
  fail = false
  await retry.click()
  await expect(retry).toBeHidden()
  await expect(link).toBeVisible()
})

test('multiple projects require selection and the list searches beyond recent visits', async ({ page }) => {
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: [project, beta], total: 2 } } }),
  )
  await page.goto('/')
  const search = page.getByRole('textbox', { name: 'Search projects' })
  await search.fill('team')
  await expect(page.getByRole('link', { name: 'Beta', exact: true })).toHaveCount(0)
  await page.getByRole('link', { name: 'Team', exact: true }).click()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Team')
})

for (const tab of ['client-errors', 'upstream-errors']) {
  test('switching retains the ' + tab + ' window but not the previous filters', async ({ page }) => {
    await page.route('**/api/v1/projects', (route) =>
      route.fulfill({ json: { data: { items: [project, beta], total: 2 } } }),
    )
    await page.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
    await page.route('**/api/v1/observations/' + tab + '**', (route) =>
      route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null, snapshot_sequence: 0 } } }),
    )
    await page.goto('/projects/team/logs?tab=' + tab + '&duration_ms=3600000&model=private')
    await page.getByRole('button', { name: 'Switch project: Team' }).click()
    await page.getByRole('searchbox', { name: 'Search projects' }).fill('beta')
    await page.getByRole('link', { name: 'Beta', exact: true }).click()
    await expect(page).toHaveURL('/projects/beta/logs?tab=' + tab + '&duration_ms=3600000')
  })
}

test('collapsed and narrow project switcher restores focus and carries only the active task', async ({ page }) => {
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: [project, beta], total: 2 } } }),
  )
  await page.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
  await page.goto('/projects/team/api-keys?key=private&filter=old')
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const breadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  const switcher = breadcrumb.getByRole('button', { name: 'Switch project: Team' })
  await switcher.press('Enter')
  const search = page.getByRole('searchbox', { name: 'Search projects' })
  await expect(search).toBeFocused()
  await expect(page.getByRole('dialog').getByRole('link', { name: 'Team', exact: true })).toHaveAttribute(
    'aria-current',
    'true',
  )
  await expect(page.getByRole('dialog').getByRole('link', { name: 'Beta', exact: true })).toHaveAttribute(
    'href',
    '/projects/beta/api-keys',
  )
  await page.keyboard.press('Escape')
  await expect(switcher).toBeFocused()
  await page.setViewportSize({ width: 320, height: 680 })
  const open = page.getByRole('button', { name: 'Open navigation' })
  await open.click()
  await expect(navigation.getByRole('link', { name: 'API Keys' })).toBeVisible()
  await expect(navigation.getByRole('button', { name: /Switch project/ })).toHaveCount(0)
  await page.keyboard.press('Escape')
  await expect(open).toBeFocused()
  await switcher.click()
  await search.press('Escape')
  await expect(switcher).toBeFocused()
  await switcher.press('Enter')
  await search.fill('beta')
  await page.getByRole('link', { name: 'Beta', exact: true }).click()
  await expect(page).toHaveURL('/projects/beta/api-keys')
  const titleSwitcher = breadcrumb.getByRole('button', { name: 'Switch project: Beta' })
  await expect(titleSwitcher).toBeFocused()
  await expect(breadcrumb.getByText('API Keys', { exact: true })).toHaveAttribute('aria-current', 'page')
  await titleSwitcher.click()
  await expect(page.getByRole('link', { name: 'Team', exact: true })).toHaveAttribute('href', '/projects/team/api-keys')
  await search.press('Escape')
  await expect(titleSwitcher).toBeFocused()
})

test('committed reset closes confirmation, warns against replay and refreshes the budget', async ({ page }) => {
  let writes = 0
  let refreshed = false
  await page.route('**/api/v1/projects/team', (route) => {
    if (writes > 0) refreshed = true
    return route.fulfill({ json: { data: { ...project, spend: { spent: writes ? '0' : '5', reset_at: null } } } })
  })
  await page.route('**/api/v1/projects/team/spend/reset', (route) => {
    writes++
    return route.fulfill({
      status: 500,
      json: { code: 'PROJECT_COMMITTED', message: 'Reload projects', commit_state: 'committed', retryable: false },
    })
  })
  await page.goto('/admin/projects/team')
  await page.getByRole('main').getByRole('button', { name: 'Reset', exact: true }).click()
  const dialog = page.getByRole('alertdialog')
  await dialog.getByRole('button', { name: 'Reset', exact: true }).click()
  await expect(dialog).toBeHidden()
  await expect(page.getByText(/Do not reset it again/)).toBeVisible()
  await expect.poll(() => refreshed).toBe(true)
  expect(writes).toBe(1)
})

for (const failure of ['notification', 'refresh']) {
  test(`committed delete distinguishes ${failure} failure and never invites a replay`, async ({ page }) => {
    let deleted = false
    await page.route('**/api/v1/projects', (route) => {
      if (deleted && failure === 'refresh') return route.fulfill({ status: 503, json: { error: 'Unavailable' } })
      const items = deleted ? [] : [project]
      return route.fulfill({ json: { data: { items, total: items.length } } })
    })
    await page.route('**/api/v1/projects/team', (route) => {
      if (route.request().method() !== 'DELETE') return route.fallback()
      deleted = true
      return failure === 'notification'
        ? route.fulfill({
            status: 500,
            json: { code: 'PROJECT_COMMITTED', message: 'Reload', commit_state: 'committed', retryable: false },
          })
        : route.fulfill({ json: { ok: true } })
    })
    await page.goto('/admin/projects')
    const actions = page.getByRole('button', { name: 'More actions for Team' })
    await actions.click()
    await page.getByRole('menuitem', { name: 'Delete project' }).click()
    const dialog = page.getByRole('alertdialog')
    await dialog.getByRole('textbox').fill('Team')
    await dialog.getByRole('button', { name: 'Delete project' }).click()
    await expect(dialog).toBeHidden()
    await expect(
      page.getByText(
        failure === 'notification'
          ? /Project deleted, but a notification failed/
          : /Project deleted, but the list could not be refreshed/,
      ),
    ).toBeVisible()
    if (failure === 'refresh') {
      await actions.click()
      await expect(page.getByRole('menuitem', { name: 'Delete project' })).toBeDisabled()
    } else await expect(actions).toHaveCount(0)
  })
}

test('committed edit locks the old snapshot until retry and then sends the reversed change', async ({ page }) => {
  const writes: unknown[] = []
  let offline = false
  let stored = project
  await page.route('**/api/v1/projects/team', (route) => {
    if (route.request().method() === 'PATCH') {
      writes.push(route.request().postDataJSON())
      stored = { ...stored, ...route.request().postDataJSON() }
      if (writes.length === 1) {
        offline = true
        return route.fulfill({
          status: 500,
          json: { code: 'PROJECT_COMMITTED', message: 'Reload', commit_state: 'committed', retryable: false },
        })
      }
    }
    if (offline) return route.fulfill({ status: 503, json: { error: 'Unavailable' } })
    return route.fulfill({ json: { data: stored } })
  })
  await page.goto('/admin/projects/team')
  const name = page.getByRole('textbox', { name: 'Name', exact: true })
  const save = page.getByRole('button', { name: 'Save', exact: true })
  await name.fill('Renamed')
  await save.click()
  await expect(page.getByText(/Project data is out of date/)).toBeVisible()
  await expect(name).toBeDisabled()
  await expect(save).toBeDisabled()
  offline = false
  await page.getByRole('button', { name: 'Retry' }).click()
  await expect(name).toBeEnabled()
  await expect(name).toHaveValue('Renamed')
  await name.fill(project.name)
  await save.click()
  await expect.poll(() => writes).toEqual([{ name: 'Renamed' }, { name: project.name }])
})
test('failed save and cancelled navigation preserve the global project draft', async ({ page }) => {
  await page.route('**/api/v1/projects/team', (route) =>
    route.request().method() === 'PATCH'
      ? route.fulfill({ status: 400, json: { error: 'Name unavailable' } })
      : route.fallback(),
  )
  await page.goto('/admin/projects/team')
  const name = page.getByRole('textbox', { name: 'Name', exact: true })
  await name.fill('Unsaved team')
  await page.getByRole('radio', { name: 'Box', exact: true }).check()
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(page.getByText('Request failed')).toBeVisible()
  await page
    .getByRole('navigation', { name: 'Primary navigation' })
    .getByRole('link', { name: 'Projects', exact: true })
    .click()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(page).toHaveURL('/admin/projects/team')
  await expect(name).toHaveValue('Unsaved team')
  await expect(page.getByRole('radio', { name: 'Box', exact: true })).toBeChecked()
})

test('default project settings preserve allocations and return from the same global editor', async ({ page }) => {
  let stored = {
    ...project,
    id: 'default',
    is_default: true,
    allow_all_models: false,
    rpm_limit: 23,
    spend_limit: '14.50',
  }
  await page.route('**/api/v1/projects/default', (route) => {
    if (route.request().method() === 'PATCH') stored = { ...stored, ...route.request().postDataJSON() }
    return route.fulfill({ json: { data: stored } })
  })
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
  await page.goto('/projects/default/settings')
  const main = page.getByRole('main')
  await expect(main.getByRole('textbox')).toHaveCount(0)
  await expect(main.getByRole('radio')).toHaveCount(0)
  await expect(main).toContainText('No models allowed')
  await expect(main).toContainText('$14.50')
  await expect(main).not.toContainText('Expiration')
  await expect(main.getByRole('spinbutton')).toHaveCount(0)
  await main.getByRole('link', { name: 'Edit project' }).click()
  await expect(page).toHaveURL('/admin/projects/default')
  await expect(page.locator('#project-rpm')).toHaveValue('23')
  await expect(main.getByRole('radio', { name: 'Orbit' })).toBeChecked()
  await main.getByRole('radio', { name: 'Rocket' }).check()
  await main.getByLabel('Name', { exact: true }).fill('Primary')
  await main.getByLabel('Description').fill('Production')
  const request = page.waitForRequest((req) => req.method() === 'PATCH' && req.url().endsWith('/projects/default'))
  await main.getByRole('button', { name: 'Save', exact: true }).click()
  expect((await request).postDataJSON()).toEqual({ icon: 'rocket', name: 'Primary', description: 'Production' })
  await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
  await page.reload()
  await expect(main.getByRole('radio', { name: 'Rocket' })).toBeChecked()
  await expect(main.getByLabel('Name', { exact: true })).toHaveValue('Primary')
  await expect(main.getByLabel('Description')).toHaveValue('Production')
  await page.locator('#project-rpm').fill('31')
  await main.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
  await page.reload()
  await page.getByRole('link', { name: 'Project workspace' }).click()
  await expect(page).toHaveURL('/projects/default/settings')
  await expect(main).toContainText('31')
  await expect(main).toContainText('Primary')
  await expect(main).toContainText('Production')
  await expect(main).toContainText('$14.50')
  await expect(main).toContainText('No models allowed')
})

test('project icon uploads preview locally, reject invalid replacements and revert to a built-in icon', async ({
  page,
}) => {
  const updates = await openModelAccess(page)
  const main = page.getByRole('main')
  const picker = main.locator('input[type=file]')
  const save = main.getByRole('button', { name: 'Save', exact: true })
  const input = {
    name: 'logo.png',
    mimeType: 'image/png',
    buffer: Buffer.from(
      'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
      'base64',
    ),
  }
  const choose = page.waitForEvent('filechooser')
  await main.getByRole('button', { name: 'Upload image' }).click()
  await (await choose).setFiles(input)
  const preview = main.getByRole('button', { name: 'Replace image' }).locator('img')
  await expect(preview).toBeVisible()
  await expect
    .poll(() => preview.evaluate((img: HTMLImageElement) => [img.naturalWidth, img.naturalHeight]))
    .toEqual([64, 64])
  const thumbnail = await preview.getAttribute('src')
  expect(updates).toEqual([])
  await picker.setInputFiles({ ...input, buffer: Buffer.from('not a png') })
  await expect(main.getByText(/Could not read this image/)).toBeVisible()
  await picker.setInputFiles({ ...input, buffer: Buffer.alloc(5 * 1024 * 1024 + 1) })
  await expect(main.getByText(/up to 5 MiB/)).toBeVisible()
  await expect(preview).toHaveAttribute('src', thumbnail!)
  await save.click()
  await expect(save).toBeDisabled()
  expect(updates).toEqual([{ icon: thumbnail }])
  await page.reload()
  await expect(preview).toHaveAttribute('src', thumbnail!)
  await main.getByRole('radio', { name: 'Orbit' }).check()
  await save.click()
  await expect.poll(() => updates[1]).toEqual({ icon: 'orbit' })
  await expect(preview).toHaveCount(0)
})

test('returning to a cached project waits for access before mounting its tasks', async ({ page }) => {
  const returning = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  let revoked = false
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: revoked ? [beta] : [project, beta], total: revoked ? 1 : 2 } } }),
  )
  await page.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
  await page.route('**/api/v1/projects/team', async (route) => {
    if (!revoked) return route.fallback()
    returning.resolve()
    await release.promise
    await route.fulfill({ status: 403, json: { error: 'Access denied' } })
  })
  await page.goto('/projects/team/settings')
  const name = page.getByRole('heading', { name: 'Team', exact: true })
  await expect(name).toBeVisible()
  await page.getByRole('button', { name: 'Switch project: Team' }).click()
  await page.getByRole('link', { name: 'Beta', exact: true }).click()
  await expect(page.getByRole('heading', { name: 'Beta', exact: true })).toBeVisible()
  revoked = true
  await page.goBack()
  await returning.promise
  try {
    await expect(page).toHaveURL('/projects/team/settings')
    await expect(name).toHaveCount(0)
    await expect(page.getByRole('heading', { name: 'Beta', exact: true })).toHaveCount(0)
  } finally {
    release.resolve()
  }
  await expect(page.getByRole('alert')).toContainText('no longer accessible')
  await expect(page.getByRole('link', { name: 'Beta', exact: true })).toBeVisible()
})

test('switching away from a project override preserves the editor until discard and opens only the target list', async ({
  page,
}) => {
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: [project, beta], total: 2 } } }),
  )
  await page.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
  await page.route('**/api/v1/projects/beta/capabilities', (route) =>
    route.fulfill({ json: { data: { ...effective, project_id: 'beta' } } }),
  )
  await page.goto('/projects/team/features/web-search')
  const override = page.getByRole('radio', { name: 'Project override' })
  await override.click()
  await page.getByRole('switch').click()
  const chooseBeta = async () => {
    await page.getByRole('button', { name: 'Switch project: Team' }).click()
    await page.getByRole('link', { name: 'Beta', exact: true }).click()
  }
  await chooseBeta()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(page).toHaveURL('/projects/team/features/web-search')
  await expect(override).toBeChecked()
  await expect(page.getByRole('switch')).toBeChecked()
  await chooseBeta()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL('/projects/beta/features')
  await expect(page.getByRole('link', { name: /Web search/ })).toContainText('Inherit global')
  await page.goBack()
  await expect(page).toHaveURL('/projects/team/features/web-search')
  await expect(page.getByRole('radio', { name: 'Inherit global' })).toBeChecked()
})

test('a project that disappears while switching leads back to the accessible list', async ({ page }) => {
  await page.route('**/api/v1/projects', (route) => route.fulfill({ json: { data: { items: [project], total: 1 } } }))
  await page.route('**/api/v1/projects/beta', (route) =>
    route.fulfill({ status: 404, json: { error: 'project not found' } }),
  )
  await page.goto('/projects/beta')
  await expect(page.getByRole('alert')).toContainText('no longer accessible')
  await expect(page.getByRole('link', { name: 'Team', exact: true })).toHaveAttribute('href', '/projects/team')
})

test('the switcher opens the shared creation form and keeps input after failure or cancelled dismissal', async ({
  page,
}) => {
  let failed = true
  await page.route('**/api/v1/projects', (route) => {
    if (route.request().method() === 'POST')
      return failed
        ? route.fulfill({ status: 400, json: { error: 'Creation blocked' } })
        : route.fulfill({ json: { data: beta } })
    return route.fulfill({ json: { data: { items: [project], total: 1 } } })
  })
  await page.route('**/api/v1/projects/beta', (route) => route.fulfill({ json: { data: beta } }))
  await page.goto('/projects/team')
  await page.getByRole('button', { name: 'Switch project: Team' }).click()
  await page.getByRole('link', { name: 'Create project' }).click()
  const sheet = page.getByRole('dialog', { name: 'Create project' })
  const name = sheet.getByRole('textbox', { name: 'Name', exact: true })
  await name.fill('Beta')
  await sheet.getByRole('button', { name: 'Create project' }).click()
  await expect(sheet.getByRole('alert')).toHaveText('Request failed')
  await expect(page.getByText(/Creation blocked/)).toHaveCount(0)
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(name).toHaveValue('Beta')
  failed = false
  await sheet.getByRole('button', { name: 'Create project' }).click()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Beta')
})

test.describe('local project reset times', () => {
  test.use({ timezoneId: 'Asia/Shanghai' })

  test('project spend cycle previews a monthly reset and keeps it on unrelated edits', async ({ page }) => {
    const policy = { type: 'monthly', day: 31, time: '09:30', timezone: 'Asia/Shanghai' }
    const next = '2030-02-28T01:30:00Z'
    let preview: unknown
    let created: Record<string, unknown> | undefined
    const updates: unknown[] = []
    let stored = { ...project, spend: { spent: '0', reset_at: null, next_reset_at: next } }
    await page.route('**/api/v1/spend/preview', (route) => {
      preview = route.request().postDataJSON()
      return route.fulfill({ json: { data: { next_reset_at: next } } })
    })
    await page.route('**/api/v1/projects', (route) => {
      if (route.request().method() !== 'POST')
        return route.fulfill({ json: { data: { items: created ? [stored] : [], total: created ? 1 : 0 } } })
      created = route.request().postDataJSON()
      stored = { ...stored, ...created }
      return route.fulfill({ json: { data: stored } })
    })
    await page.route('**/api/v1/projects/team', (route) => {
      if (route.request().method() === 'PATCH') {
        const input = route.request().postDataJSON()
        updates.push(input)
        stored = { ...stored, ...input }
      }
      return route.fulfill({ json: { data: stored } })
    })
    await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
    await page.goto('/projects?create=1')
    const sheet = page.getByRole('dialog', { name: 'Create project' })
    await sheet.getByLabel('Name', { exact: true }).fill('Team')
    await sheet.locator('#project-create-spend').fill('42.50')
    await sheet.locator('#project-create-spend-mode').click()
    await page.getByRole('option', { name: 'Monthly' }).click()
    await sheet.getByLabel('Day of month').fill('31')
    await expect(sheet.getByLabel('Time zone (IANA)')).toHaveCount(0)
    await sheet.getByRole('button', { name: 'Choose time', exact: true }).click()
    for (const [unit, value] of [
      ['Hour', '09'],
      ['Minute', '30'],
    ]) {
      await page.getByRole('combobox', { name: unit, exact: true }).click()
      await page.getByRole('option', { name: value, exact: true }).click()
    }
    await page.getByRole('button', { name: 'Confirm', exact: true }).click()
    await expect(sheet.getByLabel('Reset time')).toHaveValue('09:30')
    await expect.poll(() => preview).toEqual(policy)
    await expect(sheet).toContainText('09:30. Available after reset: $42.50')
    await sheet.getByRole('button', { name: 'Create project' }).click()
    const main = page.getByRole('main')
    await expect(main).toContainText('Monthly on day 31')
    await expect(main).toContainText('Next reset: 02/28/2030, 09:30')
    await expect(main).not.toContainText('Asia/Shanghai')
    expect(created).toMatchObject({ spend_limit: '42.50', spend_reset_policy: policy })
    await page.goto('/projects/team/settings')
    await expect(main).toContainText('Monthly on day 31')
    await main.getByRole('link', { name: 'Edit project' }).click()
    await expect(main.getByLabel('Day of month')).toHaveValue('31')
    await main.getByLabel('Description').fill('Team budget')
    const save = main.getByRole('button', { name: 'Save', exact: true })
    await save.click()
    await expect(save).toBeDisabled()
    await expect.poll(() => updates[0]).toEqual({ description: 'Team budget' })
    await main.locator('#project-spend-mode').click()
    await page.getByRole('option', { name: /Fixed/ }).click()
    await save.click()
    await expect.poll(() => updates[1]).toEqual({ spend_reset_policy: null })
    await expect(main.locator('#project-spend')).toHaveValue('42.50')
  })

  test('project spend cycle requires a confirmed display currency and a successful local time preview', async ({
    page,
  }) => {
    let currencyReady = false
    let submissions = 0
    await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
    await page.route('**/api/v1/currency', (route) =>
      currencyReady
        ? route.fulfill({
            json: {
              data: { custom: { symbol: '¥', usd_rate: '7', first_rate: '7', configured_at: '2026-10-28T08:00:00Z' } },
            },
          })
        : route.fulfill({ status: 503, json: { error: 'Unavailable' } }),
    )
    await page.route('**/api/v1/projects', (route) => {
      if (route.request().method() === 'POST') submissions++
      return route.fulfill({ json: { data: { items: [project], total: 1 } } })
    })
    await page.route('**/api/v1/spend/preview', (route) =>
      route.request().postDataJSON().day === 2
        ? route.fulfill({ status: 400, json: { error: 'invalid spend reset IANA timezone' } })
        : route.fulfill({ json: { data: { next_reset_at: '2031-01-01T00:00:00Z' } } }),
    )
    await page.goto('/projects?create=1')
    const sheet = page.getByRole('dialog')
    await sheet.locator('#project-create-name').fill('Custom')
    await sheet.locator('#project-create-spend-mode').click()
    await page.getByRole('option', { name: '每月', exact: true }).click()
    const submit = sheet.locator('button[type=submit]')
    const amount = sheet.locator('#project-create-spend')
    await expect(sheet).toContainText('自定义币种未能加载')
    await expect(amount).toHaveCount(0)
    await expect(submit).toBeDisabled()
    currencyReady = true
    await sheet.getByRole('button', { name: '重试' }).click()
    await amount.fill('45')
    await expect(sheet).toContainText('重置后可用额度：¥45.00')
    const day = sheet.locator('#project-create-spend-day')
    await day.fill('2')
    await expect(submit).toBeDisabled()
    await expect(sheet).toContainText('服务器无法识别设备的本地时间')
    await expect(sheet).not.toContainText('invalid spend reset')
    await expect(sheet).not.toContainText('重置后可用额度')
    await day.press('Enter')
    await day.fill('1')
    await expect(sheet).toContainText('重置后可用额度：¥45.00')
    await expect(submit).toBeEnabled()
    expect(submissions).toBe(0)
  })
})

async function openModelAccess(
  page: Page,
  initial: Omit<typeof project, 'rpm_limit'> & { rpm_limit: number | null } = project,
) {
  let stored = initial
  const updates: Record<string, unknown>[] = []
  await page.route('**/api/v1/projects/team', async (route) => {
    if (route.request().method() === 'PATCH') {
      const input = route.request().postDataJSON()
      updates.push(input)
      stored = { ...stored, ...input, updated_at: new Date(Date.parse(stored.updated_at) + 1000).toISOString() }
    }
    await route.fulfill({ json: { data: stored } })
  })
  await page.route('**/api/v1/models', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          {
            id: modelId,
            model_id: modelName,
            display_name: 'GPT 5.6 Sol',
            balance: 'weighted',
            is_enabled: true,
            created_at: '2026-08-17T00:00:00Z',
            targets: [],
          },
          {
            id: secondModelId,
            model_id: secondModelName,
            display_name: null,
            balance: 'priority',
            is_enabled: true,
            created_at: '2026-08-17T00:00:00Z',
            targets: [],
          },
        ]),
      },
    })
  })
  const models = page.waitForResponse('**/api/v1/models')
  await page.goto('/admin/projects/team')
  await (await models).finished()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Edit project')
  await expect(page.locator('#project-name')).toHaveValue('Team')
  return updates
}

test('Project groups and filters model permissions and clears the list when all models are allowed', async ({
  page,
}) => {
  const updates = await openModelAccess(page)
  await page.setViewportSize({ width: 544, height: 832 })
  const allowAllModels = page.getByRole('switch', { name: 'Allow all models' })
  await expect(allowAllModels).toBeChecked()
  await expect(page.getByRole('combobox', { name: 'Select allowed models' })).toHaveCount(0)
  await allowAllModels.click()
  await expect(allowAllModels).not.toBeChecked()
  const modelPicker = page.locator('#project-model-picker')
  await expect(modelPicker).toContainText('Allowed: 2')
  await modelPicker.click()
  const modelMenu = page.locator('[data-slot="popover-content"]')
  const modelSearch = modelMenu.getByPlaceholder('Search models…')
  await expect(modelSearch).toBeVisible()
  await expect(modelMenu.getByText('GPT 5.6 Sol', { exact: true })).toBeVisible()
  await expect(modelMenu.getByText(modelName, { exact: true })).toBeVisible()
  await modelSearch.fill('GPT 5.6 Sol')
  await expect(modelMenu.getByText(modelName, { exact: true })).toBeVisible()
  await modelSearch.fill('luna')
  await expect(modelMenu.getByText(secondModelName, { exact: true })).toBeVisible()
  await expect(modelMenu.getByText(modelName, { exact: true })).toBeHidden()
  await modelSearch.fill('')
  await modelMenu.getByText(secondModelName, { exact: true }).click()
  await expect(modelPicker).toContainText('Allowed: 1')
  const allowedGroup = modelMenu.getByRole('group', { name: 'Allowed models' })
  const unallowedGroup = modelMenu.getByRole('group', { name: 'Not allowed' })
  await expect(allowedGroup).toBeVisible()
  await expect(unallowedGroup).toBeVisible()
  const [allowedGroupBox, unallowedGroupBox] = await Promise.all([
    allowedGroup.boundingBox(),
    unallowedGroup.boundingBox(),
  ])
  if (!allowedGroupBox || !unallowedGroupBox) throw new Error('Model permission groups are not visible')
  expect(allowedGroupBox.y).toBeLessThan(unallowedGroupBox.y)
  await page.keyboard.press('Escape')
  await page.setViewportSize({ width: 493, height: 832 })

  const rpm = page.locator('#project-rpm')
  await expect(rpm).toHaveValue('')
  await expect(page.locator('#project-expires')).toHaveCount(0)
  await rpm.fill('2')
  await page.locator('#project-spend').fill('12.50')
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
  expect(updates).toEqual([expect.objectContaining({ allow_all_models: false, model_ids: [modelId], rpm_limit: 2 })])

  await page.setViewportSize({ width: 1280, height: 720 })
  await page.reload()
  await expect(rpm).toHaveValue('2')
  await expect(page.locator('#project-spend')).toHaveValue('12.50')
  await expect(page.locator('#project-expires')).toHaveCount(0)
  expect(updates[0]).not.toHaveProperty('name')
  await expect(allowAllModels).not.toBeChecked()
  await expect(modelPicker).toContainText('Allowed: 1')
  await allowAllModels.click()
  await expect(allowAllModels).toBeChecked()
  await expect(modelPicker).toHaveCount(0)
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect.poll(() => updates[1]).toMatchObject({ allow_all_models: true, model_ids: [] })
})

test('an allocation failure keeps the draft and retry clears only this project’s limits', async ({ page }) => {
  const updates = await openModelAccess(page, { ...project, rpm_limit: 22 })
  await page.route(
    '**/api/v1/projects/team',
    (route) =>
      route.request().method() === 'PATCH'
        ? route.fulfill({ status: 400, json: { error: 'Limit rejected' } })
        : route.fallback(),
    { times: 1 },
  )
  const rpm = page.locator('#project-rpm')
  await expect(rpm).toHaveValue('22')
  await rpm.clear()
  const save = page.getByRole('button', { name: 'Save', exact: true })
  await save.click()
  await expect(page.getByText('Request failed')).toBeVisible()
  await expect(rpm).toHaveValue('')
  await save.click()
  await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
  expect(updates).toEqual([{ rpm_limit: null }])
  await page.reload()
  await expect(rpm).toHaveValue('')
})

test('A project can deny its last model and persist an empty allowlist', async ({ page }) => {
  const updates = await openModelAccess(page, { ...project, allow_all_models: false, model_ids: [modelId] })
  const picker = page.locator('#project-model-picker')
  await expect(picker).toContainText('Allowed: 1')
  await picker.click()
  const menu = page.locator('[data-slot="popover-content"]')
  await menu.getByText('GPT 5.6 Sol', { exact: true }).click()
  await expect(picker).toContainText('Allowed: 0')
  await expect(menu.getByRole('group', { name: 'Allowed models' })).toHaveCount(0)
  await expect(menu.getByRole('group', { name: 'Not allowed' })).toBeVisible()
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
  expect(updates).toEqual([expect.objectContaining({ allow_all_models: false, model_ids: [] })])
  await page.reload()
  await expect(page.locator('#project-allow-all-models')).not.toBeChecked()
  await expect(picker).toContainText('Allowed: 0')
  await picker.click()
  await expect(menu.getByRole('group', { name: 'Not allowed' })).toContainText('GPT 5.6 Sol')
})

const effective = projectCapabilitiesFixture(project.id)
test('project media selectors support keyboard selection and switching audio mode', async ({ page }) => {
  const data = projectCapabilitiesFixture(project.id, true)
  for (const kind of ['image', 'audio'] as const) {
    const config = data.media_understanding[kind]
    Object.assign(config, {
      mode: 'override',
      override: { mode: 'override', config: { enabled: true, model_id: modelId, thinking_level: null } },
      global_enabled: true,
    })
    Object.assign(config.effective, {
      enabled: true,
      state: 'available',
      model_id: modelId,
      eligible_models: [
        { id: modelId, display_name: modelName, model_id: modelId, supported_thinking_levels: ['low', 'high'] },
      ],
    })
  }
  await page.route('**/api/v1/projects/team/capabilities', (route) => route.fulfill({ json: { data } }))
  await page.goto('/projects/team/features/media-understanding')
  for (const id of ['proj-mu-img-thinking', 'proj-mu-aud-thinking']) {
    const trigger = page.locator(`#${id}`)
    await trigger.press('Enter')
    await page.keyboard.press('End')
    await page.keyboard.press('Enter')
    await expect(trigger).toHaveText('high')
  }
  const mode = page.locator('#proj-mu-aud-exec-mode')
  await mode.click()
  await page.getByRole('option', { name: 'STT transcription bridge' }).click()
  await expect(mode).toHaveText('STT transcription bridge')
  await expect(page.locator('#proj-mu-aud-stt-route')).toBeVisible()
})

const inherited = effective.web_fetch
const generation = effective.media_generation.image

for (const locale of ['en-US', 'zh-CN']) {
  test(`CLI web reading works without a search route (${locale})`, async ({ page, context }) => {
    const english = locale === 'en-US'
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.route('**/api/v1/web-search/external-routes', (route) => route.fulfill({ json: { data: [] } }))
    let fetchView = inherited
    const view = () => ({ data: { ...effective, web_fetch: fetchView } })
    await page.route('**/api/v1/projects/team/capabilities', (route) => route.fulfill({ json: view() }))
    const endpoint = '**/api/v1/projects/team/features/web-fetch'
    await page.route(endpoint, (route) => {
      const override = route.request().postDataJSON()
      fetchView = { mode: override.mode, override, effective: override.config }
      return route.fulfill({ json: view() })
    })
    await page.goto('/projects/team/features/web-search')
    const section = page.getByRole('region', { name: english ? 'CLI webpage reading' : 'CLI 网页读取' })
    await expect(page.getByRole('region', { name: english ? 'Web search' : '联网搜索', exact: true })).toBeVisible()
    await expect(section).toHaveCount(0)
    const settings = await context.newPage()
    await prepareApp(settings)
    await settings.goto('/account#experimental-features')
    const experiments = settings.locator('#experimental-features-enabled')
    await experiments.click()
    await section.getByRole('radio', { name: english ? 'Project override' : '单独配置' }).click()
    await section.getByRole('switch').click()
    await experiments.click()
    await expect(section.getByRole('switch')).toBeChecked()
    const saved = page.waitForResponse(endpoint)
    await section.getByRole('button', { name: english ? 'Save' : '保存', exact: true }).click()
    expect((await saved).request().postDataJSON()).toEqual({ mode: 'override', config: { enabled: true } })
    await expect(section).toHaveCount(0)
    await experiments.click()
    await page.reload()
    await expect(section.getByRole('switch')).toBeChecked()
    await expect(page.locator('#proj-ws-route')).toHaveCount(0)
  })
}

for (const outcome of ['conflict', 'committed', 'truncated']) {
  test(`Project web search ${outcome} keeps the error visible after a verified draft reset`, async ({ page }) => {
    let reads = 0
    await page.route('**/api/v1/projects/team/capabilities', (route) => {
      reads++
      return route.fulfill({ json: { data: effective } })
    })
    await page.route('**/api/v1/projects/team/features/web-search', (route) =>
      outcome === 'truncated'
        ? route.fulfill({ contentType: 'application/json', body: '{"data":' })
        : route.fulfill({
            status: outcome === 'conflict' ? 409 : 500,
            json: {
              message: 'Web write needs review',
              code: 'WEB_CHANGE',
              commit_state: outcome === 'conflict' ? 'none' : 'committed',
              retryable: false,
            },
          }),
    )
    await page.goto('/projects/team/features/web-search')
    const section = page.getByRole('region', { name: 'Web search', exact: true })
    await section.getByRole('radio', { name: 'Project override' }).click()
    const before = reads
    await section.getByRole('button', { name: 'Save', exact: true }).click()
    await expect.poll(() => reads).toBeGreaterThan(before)
    await expect(section.getByRole('radio', { name: 'Inherit global' })).toBeChecked()
    await expect(section.getByRole('button', { name: 'Save', exact: true })).toHaveCount(0)
    await expect(page.getByRole('alert')).toHaveText('Request failed')
    await expect(page.getByText(/Web write needs review/)).toHaveCount(0)
  })
}

test('Project web search verification keeps the unsaved reading draft guarded', async ({ page, context }) => {
  const settings = await context.newPage()
  await prepareApp(settings)
  await settings.goto('/account#experimental-features')
  await settings.locator('#experimental-features-enabled').click()
  let stale = false
  await page.route('**/api/v1/projects/team/capabilities', (route) =>
    route.fulfill({
      json: { data: stale ? { ...effective, web_fetch: { ...inherited, effective: { enabled: true } } } : effective },
    }),
  )
  await page.route('**/api/v1/projects/team/features/web-search', (route) => {
    stale = true
    return route.fulfill({ status: 409, json: { message: 'Conflict', commit_state: 'none' } })
  })
  await page.goto('/projects/team/features/web-search')
  const search = page.getByRole('region', { name: 'Web search', exact: true })
  const reading = page.getByRole('region', { name: 'CLI webpage reading' })
  for (const section of [search, reading]) await section.getByRole('radio', { name: 'Project override' }).click()
  await reading.getByRole('switch').click()
  await search.getByRole('button', { name: 'Save', exact: true }).click()
  const retry = page.getByRole('button', { name: 'Retry' }).first()
  await expect(retry).toBeEnabled({ timeout: 23000 })
  await page.getByRole('link', { name: 'Advanced Features', exact: true }).last().click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Keep editing' }).click()
  await expect(page).toHaveURL(/team\/features\/web-search$/)
  stale = false
  await retry.click()
  await expect(search.getByRole('radio', { name: 'Inherit global' })).toBeChecked()
  await expect(reading.getByRole('switch')).toBeChecked()
  await expect(reading.getByRole('button', { name: 'Save', exact: true })).toBeEnabled()
})

test('Project web search unknown write needs a complete capabilities GET to reset the draft', async ({ page }) => {
  let stale = false
  await page.route('**/api/v1/projects/team/capabilities', (route) =>
    route.fulfill({ json: stale ? {} : { data: effective } }),
  )
  await page.route('**/api/v1/projects/team/features/web-search', (route) => {
    stale = true
    return route.fulfill({
      status: 500,
      json: { message: 'Unknown write', commit_state: 'unknown', retryable: false, code: 'INTERNAL_ERROR' },
    })
  })
  await page.goto('/projects/team/features/web-search')
  const section = page.getByRole('region', { name: 'Web search', exact: true })
  await section.getByRole('radio', { name: 'Project override' }).click()
  await section.getByRole('button', { name: 'Save', exact: true }).click()
  const retry = page.getByRole('button', { name: 'Retry' }).first()
  await expect(retry).toBeVisible({ timeout: 23000 })
  await expect(section).toHaveCount(0)
  const back = page.getByRole('link', { name: 'Advanced Features', exact: true }).last()
  await back.click()
  await expect(page).toHaveURL(/team\/features$/)
  await expect(page.getByRole('alertdialog')).toHaveCount(0)
  await page.goBack()
  await expect(page).toHaveURL(/team\/features\/web-search$/)
  await expect(retry).toBeEnabled({ timeout: 23000 })
  await expect(section).toHaveCount(0)
  stale = false
  await retry.click()
  await expect(section.getByRole('radio', { name: 'Inherit global' })).toBeChecked()
})
test('Project can enable search despite a disabled default, then restore inheritance without changing another project', async ({
  page,
}) => {
  let search = effective.web_search
  await page.route('**/api/v1/web-search/external-routes', (route) =>
    route.fulfill({
      json: { data: [{ id: modelId, model_id: modelName, display_name: 'Search service', available: true }] },
    }),
  )
  const view = () => {
    const web_fetch = { ...inherited, effective: { enabled: search.effective.enabled } }
    return { data: { ...effective, web_search: search, web_fetch } }
  }
  await page.route('**/api/v1/projects/team/capabilities', (route) => route.fulfill({ json: view() }))
  await page.route('**/api/v1/projects/beta', (route) =>
    route.fulfill({ json: { data: { ...project, id: 'beta', name: 'Beta' } } }),
  )
  await page.route('**/api/v1/projects/beta/capabilities', (route) =>
    route.fulfill({ json: { data: { ...effective, project_id: 'beta' } } }),
  )
  const endpoint = '**/api/v1/projects/team/features/web-search'
  await page.route(endpoint, (route) => {
    const override = route.request().postDataJSON()
    search =
      override.mode === 'inherit'
        ? effective.web_search
        : {
            ...effective.web_search,
            mode: override.mode,
            override,
            effective: { ...effective.web_search.effective, ...override.config },
          }
    return route.fulfill({ json: view() })
  })
  const link = page.getByRole('link', { name: /Web search/ })
  await page.goto('/projects/team/features')
  await expect(link).toContainText('Inherit global')
  await expect(link).toContainText('Disabled')
  await link.click()
  await expect(page).toHaveURL(/team\/features\/web-search$/)
  const searchSection = page.getByRole('region', { name: 'Web search', exact: true })
  const mode = searchSection.getByRole('radiogroup', { name: 'Web search' })
  const inherit = mode.getByRole('radio', { name: 'Inherit global' })
  const override = mode.getByRole('radio', { name: 'Project override' })
  await expect(inherit).toBeChecked()
  await inherit.press('End')
  await expect(override).toBeFocused()
  await expect(override).toBeChecked()
  await override.press('Home')
  await expect(inherit).toBeFocused()
  await expect(inherit).toBeChecked()
  await inherit.press('ArrowLeft')
  await expect(override).toBeFocused()
  await override.press('Space')
  await expect(override).toBeChecked()
  await override.click()
  await expect(override).toBeChecked()
  await page.keyboard.press('Tab')
  await page.keyboard.press('Shift+Tab')
  await expect(override).toBeFocused()
  await searchSection.getByRole('switch').click()
  await searchSection.getByRole('combobox').click()
  await page.getByRole('option', { name: 'Search service' }).click()
  const save = async () => {
    const response = page.waitForResponse(endpoint)
    await searchSection.getByRole('button', { name: 'Save', exact: true }).click()
    return (await response).request().postDataJSON()
  }
  expect(await save()).toEqual({
    mode: 'override',
    config: { enabled: true, backend: { kind: 'external', route_id: modelName } },
  })
  await page.reload()
  await expect(searchSection.getByRole('switch')).toBeChecked()
  await page.goto('/projects/beta/features')
  await expect(link).toContainText('Disabled')
  await page.goto('/projects/team/features')
  await expect(link).toContainText('Project override')
  await expect(link).toContainText('Enabled')
  await expect(page.getByRole('link', { name: /Credential Protection/ })).toContainText('Inherit global')
  await link.click()
  await inherit.click()
  expect(await save()).toEqual({ mode: 'inherit' })
  await page.goto('/projects/team/features')
  await expect(link).toContainText('Inherit global')
  await expect(link).toContainText('Disabled')
  await expect(page.getByRole('link', { name: /History recall/ })).toHaveAttribute(
    'href',
    '/projects/team/api-keys?focus=history-recall',
  )
})

test('Project search, understanding and generation overrides save independently and survive reload', async ({
  page,
}) => {
  const enabled = { ...inherited, effective: { enabled: true } }
  const config = {
    ...projectCapabilitiesFixture(project.id, true),
    media_understanding: {
      ...effective.media_understanding,
      image: {
        ...effective.media_understanding.image,
        global_enabled: true,
        effective: { ...effective.media_understanding.image.effective, enabled: true },
      },
    },
    media_generation: { ...effective.media_generation, image: { ...generation, ...enabled } },
  }
  await page.route('**/api/v1/projects/team/capabilities', (route) => route.fulfill({ json: { data: config } }))
  const featureSection = (name: string) => page.getByRole('region', { name, exact: true })
  const features = [
    { section: featureSection('Image Generation'), path: 'media-generation/image', fields: {} },
    {
      section: featureSection('Image & Document Understanding'),
      path: 'media-understanding/image',
      fields: { model_id: null, thinking_level: null },
    },
    {
      section: featureSection('Web search'),
      path: 'web-search',
      fields: { backend: { kind: 'external', route_id: 'search' } },
    },
  ]
  await page.goto('/projects/team/features')
  const back = page.getByRole('link', { name: 'Advanced Features', exact: true }).last()
  const open = (path: string) => page.locator('a[href="/projects/team/features/' + path.split('/')[0] + '"]').click()
  for (const { section, path, fields } of features) {
    await open(path)
    await section.getByRole('radio', { name: 'Project override' }).click()
    await expect(section.getByRole('switch')).toBeChecked()
    await section.getByRole('switch').click()
    const endpoint = `**/api/v1/projects/team/features/${path}`
    await page.route(endpoint, async (route) => {
      const override = route.request().postDataJSON()
      const view = { mode: override.mode, override, effective: override.config, global_enabled: true }
      if (path === 'web-search') {
        config.web_search = { ...view, effective: { ...effective.web_search.effective, ...override.config } }
        config.web_fetch.effective.enabled = config.web_search.effective.enabled
      } else if (path === 'media-understanding/image')
        config.media_understanding.image = {
          ...view,
          effective: { ...effective.media_understanding.image.effective, ...override.config },
        }
      else config.media_generation.image = { ...generation, ...view }
      await route.fulfill({ json: { data: config } })
    })
    const response = page.waitForResponse(endpoint)
    await section.getByRole('button', { name: 'Save', exact: true }).click()
    const request = (await response).request()
    expect(request.method()).toBe('PUT')
    expect(request.postDataJSON()).toEqual({ mode: 'override', config: { enabled: false, ...fields } })
    await expect(section.getByRole('status').getByText('Disabled', { exact: true })).toBeVisible()
    await expect(section.getByRole('button', { name: 'Save', exact: true })).toHaveCount(0)
    await back.click()
  }
  await expect(page).toHaveURL(/team\/features$/)
  await page.reload()
  for (const { section, path } of features) {
    await open(path)
    await expect(section.getByRole('switch')).toBeVisible()
    await expect(section.getByRole('switch')).not.toBeChecked()
    await back.click()
  }
})

test('project saves keep an independent failed override editable while the next section succeeds', async ({ page }) => {
  const gate = Promise.withResolvers<void>()
  const writes: string[] = []
  await page.route('**/api/v1/projects/team/features/media-generation/*', async (route) => {
    const kind = new URL(route.request().url()).pathname.split('/').at(-1)!
    writes.push(kind)
    if (kind === 'image') {
      await gate.promise
      return route.fulfill({ status: 400, json: { error: 'Image override rejected' } })
    }
    const override = route.request().postDataJSON()
    const speech = { ...generation, mode: override.mode, effective: override.config, override }
    const image = { ...generation, global_enabled: true }
    return route.fulfill({ json: { data: { ...effective, media_generation: { image, speech } } } })
  })
  await page.goto('/projects/team/features/media-generation')
  const image = page.getByRole('region', { name: 'Image Generation', exact: true })
  const speech = page.getByRole('region', { name: 'Speech Generation', exact: true })
  const save = (section: typeof image) => section.getByRole('button', { name: 'Save', exact: true })
  for (const section of [image, speech]) {
    await section.getByRole('radio', { name: 'Project override' }).click()
    await section.getByRole('switch').click()
    await save(section).click()
    await expect(save(section)).toBeDisabled()
  }
  await expect.poll(() => writes).toEqual(['image'])
  gate.resolve()
  await expect(image.getByRole('alert')).toContainText('Request failed')
  await expect(image).not.toContainText('Image override rejected')
  await expect(save(speech)).toHaveCount(0)
  await expect(speech.getByRole('switch')).toBeChecked()
  await expect(image.getByRole('switch')).toBeChecked()
  await expect(save(image)).toBeEnabled()
  expect(writes).toEqual(['image', 'speech'])
})

const privateRules = '/api/v1/projects/team/redaction/custom-rules'

async function openPrivateRules(page: Page, initiallyEmpty = false) {
  await page.route('**/api/v1/reversible-redaction/rules', (route) => route.fulfill({ json: { data: { rules: [] } } }))
  const globalWrites: string[] = []
  await page.route(/\/api\/v1\/reversible-redaction\/custom-rules(?:\/[^/]+)?$/, (route) => {
    if (route.request().method() !== 'GET') globalWrites.push(route.request().url())
    return route.fulfill({ json: { data: [] } })
  })
  let rules = initiallyEmpty
    ? []
    : [
        {
          id: 'private',
          name: 'Internal token',
          enabled: true,
          description: '',
          spec: { mode: 'simple', text: 'internal-secret' },
        },
      ]
  let failCreation = true
  await page.route(new RegExp(`${privateRules}(?:/[^/]+)?$`), (route) => {
    const request = route.request()
    if (request.method() === 'GET') return route.fulfill({ json: { data: rules } })
    if (request.method() === 'POST' && failCreation) {
      failCreation = false
      return route.fulfill({ status: 503, json: { error: 'Project save unavailable' } })
    }
    if (request.method() === 'DELETE') {
      rules = []
      return route.fulfill({ json: { ok: true } })
    }
    rules = [{ ...request.postDataJSON(), id: 'private' }]
    return route.fulfill({ json: { data: rules[0] ?? null } })
  })
  await page.goto('/projects/team/features')
  await page.getByRole('link', { name: /Credential Protection/ }).click()
  await page.getByRole('tab', { name: 'Project rules' }).click()
  return { trigger: page.getByRole('button', { name: 'Edit custom rule' }), globalWrites }
}

test('private rules protect every dismissal path and cancel navigation without losing input', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 })
  const { trigger } = await openPrivateRules(page)
  await exerciseRuleDismissal(page, trigger)
  await trigger.click()
  const name = page.getByLabel('Rule name')
  await name.fill('Private draft')
  await page.goBack()
  const confirm = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  await confirm.getByRole('button', { name: 'Keep editing' }).click()
  await expect(name).toHaveValue('Private draft')
  await page.goBack()
  await confirm.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/team\/features$/)
  await expect(confirm).toHaveCount(0)
})

test('private rule validation, pending save and retry stay scoped to the project', async ({ page }) => {
  const { trigger, globalWrites } = await openPrivateRules(page)
  await exerciseRuleSave(page, trigger, `${privateRules}/private`)
  expect(globalWrites).toEqual([])
})

test('private creation retries with the original text on a small screen and reopens masked', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 520 })
  const { trigger, globalWrites } = await openPrivateRules(page, true)
  await page.getByRole('button', { name: 'Add project rule' }).click()
  const editor = page.getByRole('dialog', { name: 'Add project rule' })
  await editor.getByLabel('Rule name').fill('Local token')
  const secret = editor.getByLabel('Text to protect')
  await editor.getByRole('button', { name: 'Show secret' }).click()
  await secret.fill('project-only-text')
  const create = editor.getByRole('button', { name: 'Add rule' })
  await expect(create).toBeInViewport()
  await create.click()
  await expect(editor.getByRole('alert')).toHaveText('The request failed.')
  await expect(secret).toHaveValue('project-only-text')
  const request = page.waitForRequest(
    (request) => request.method() === 'POST' && new URL(request.url()).pathname === privateRules,
  )
  await create.click()
  expect((await request).postDataJSON()).toEqual({
    name: 'Local token',
    description: '',
    enabled: true,
    spec: { mode: 'simple', text: 'project-only-text' },
  })
  await expect(editor).toBeHidden()
  await expect(page.getByText('Local token', { exact: true })).toBeVisible()
  await trigger.click()
  const reopened = page.getByRole('dialog', { name: 'Edit custom rule' })
  await expect(reopened.getByLabel('Text to protect')).toHaveValue('project-only-text')
  await expect(reopened.getByRole('button', { name: 'Show secret' })).toHaveAttribute('aria-pressed', 'false')
  expect(globalWrites).toEqual([])
})

test('private deletion keeps confirmation pending and retries without touching global rules', async ({ page }) => {
  const { globalWrites } = await openPrivateRules(page)
  const gate = Promise.withResolvers<void>()
  let attempts = 0
  await page.route(`**${privateRules}/private`, async (route) => {
    expect(route.request().method()).toBe('DELETE')
    if (++attempts > 1) return route.fallback()
    await gate.promise
    return route.fulfill({ status: 503, json: { error: 'Fixture delete unavailable' } })
  })
  await page.getByRole('button', { name: 'Delete rule' }).click()
  const confirm = page.getByRole('alertdialog', { name: 'Delete “Internal token”?' })
  const remove = confirm.getByRole('button', { name: 'Delete rule' })
  try {
    await remove.click()
    await page.keyboard.press('Escape')
    await expect(remove).toBeDisabled()
    await expect(confirm.getByRole('button', { name: 'Cancel' })).toBeDisabled()
  } finally {
    gate.resolve()
  }
  await expect(confirm.getByRole('alert')).toHaveText('The request failed.')
  await remove.click()
  await expect(confirm).toBeHidden()
  await expect(page.getByText('Internal token')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Add project rule' })).toBeFocused()
  expect(attempts).toBe(2)
  expect(globalWrites).toEqual([])
})

test('Project credential protection protects unsaved changes, persists a project override and returns to the global default', async ({
  page,
}) => {
  await page.route('**/api/v1/reversible-redaction/rules', (route) =>
    route.fulfill({
      json: {
        data: {
          prefilter: '',
          filter: '',
          rules: [
            {
              name: 'Example key',
              id: 'example-key',
              description: 'Example',
              enabled: true,
              target: 'token',
              regex: null,
              path: null,
              secret_group: 0,
              keywords: [],
              filter: '',
              components: [],
              skip_report: false,
              specificity: 1,
              confidence: 'high',
            },
          ],
        },
      },
    }),
  )
  await page.route('**/api/v1/reversible-redaction/custom-rules', (route) => route.fulfill({ json: { data: [] } }))
  await page.route('**/api/v1/projects/team/redaction/custom-rules', (route) => route.fulfill({ json: { data: [] } }))
  let protection = effective.reversible_redaction
  await page.route('**/api/v1/projects/team/capabilities', (route) =>
    route.fulfill({ json: { data: { ...effective, reversible_redaction: protection } } }),
  )
  const endpoint = '**/api/v1/projects/team/features/reversible-redaction'
  await page.route(endpoint, (route) => {
    const override = route.request().postDataJSON()
    protection =
      override.mode === 'inherit'
        ? effective.reversible_redaction
        : { ...effective.reversible_redaction, mode: override.mode, override, effective: override.config }
    return route.fulfill({ json: { data: { ...effective, reversible_redaction: protection } } })
  })
  await page.goto('/projects/team/features')
  const link = page.getByRole('link', { name: /Credential Protection/ })
  await link.click()
  await page.getByRole('radio', { name: 'Project override' }).click()
  const toggle = page.getByRole('switch', { name: 'Credential Protection', exact: true })
  await expect(toggle).not.toBeChecked()
  await expect(page.getByRole('tabpanel')).toContainText('Disabled')
  const rule = page.getByRole('switch', { name: /Example key/ })
  await rule.click()
  const cancel = page.getByRole('button', { name: 'Cancel', exact: true })
  await cancel.click()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(rule).not.toBeChecked()
  await cancel.click()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page.getByRole('radio', { name: 'Inherit global' })).toBeChecked()
  await page.getByRole('radio', { name: 'Project override' }).click()
  await expect(rule).toBeChecked()
  await toggle.click()
  await page.getByRole('tab', { name: 'Project rules' }).click()
  await page.getByRole('button', { name: 'Add project rule' }).click()
  const editor = page.getByRole('dialog', { name: 'Add project rule' })
  await editor.getByLabel('Rule name').fill('Private draft')
  await page.goBack()
  const confirm = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  await expect(confirm).toHaveCount(1)
  await confirm.getByRole('button', { name: 'Keep editing' }).click()
  await expect(editor.getByLabel('Rule name')).toHaveValue('Private draft')
  await editor.getByRole('button', { name: 'Cancel' }).click()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await expect(editor).toBeHidden()
  await page.getByRole('tab', { name: 'Protection', exact: true }).click()
  await expect(toggle).toBeChecked()
  const back = page.getByRole('link', { name: 'Advanced Features', exact: true }).last()
  await back.click()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(toggle).toBeChecked()
  const save = page.getByRole('button', { name: 'Save', exact: true })
  await page.route(
    endpoint,
    (route) => route.fulfill({ status: 503, json: { error: 'Protection override unavailable', commit_state: 'none' } }),
    { times: 1 },
  )
  await save.click()
  const failure = page.getByRole('tabpanel').getByRole('alert')
  await expect(failure).toContainText('Request failed')
  await expect(toggle).toBeChecked()
  await save.click()
  await expect(save).toHaveCount(0)
  await expect(failure).toHaveCount(0)
  await expect(page.getByRole('status').filter({ hasText: 'Enabled' }).first()).toBeVisible()
  await page.reload()
  await expect(toggle).toBeChecked()
  await page.getByRole('radio', { name: 'Inherit global' }).click()
  await save.click()
  await expect(save).toHaveCount(0)
  await expect(page.getByRole('status').filter({ hasText: 'Disabled' }).first()).toBeVisible()
  await back.click()
  await expect(link).toContainText('Inherit global')
  await expect(link).toContainText('Disabled')
})
