import { emptyStats } from './stats-fixtures'
import { expect, test, type Page } from '@playwright/test'
import { communityCapabilities, prepareApp } from './prepare-app'

const projects = ['omp', 'Default', 'test', 'StraviaRelease'].map((name) => ({
  id: name.toLowerCase(),
  name,
  is_default: name === 'Default',
  is_enabled: true,
  description: '',
  api_key_count: 1,
  allow_all_models: true,
  model_ids: [],
}))

test.beforeEach(async ({ page }) => prepareApp(page))

async function openProjects(page: Page, items = projects) {
  await page.route('**/api/v1/projects/*', (route) =>
    route.fulfill({
      json: {
        data: items.find((item) =>
          route
            .request()
            .url()
            .endsWith('/' + item.id),
        ),
      },
    }),
  )
  await page.addInitScript(() =>
    localStorage.setItem('stravia:projects:recent', JSON.stringify({ version: 1, state: ['omp', 'private'] })),
  )
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: items, total: items.length } } }),
  )
  await page.goto('/projects')
  const main = page.getByRole('main')
  await main.getByRole('textbox', { name: 'Search projects' }).waitFor()
  return main
}

test('project shortcuts respect recent, default and description filters across navigation', async ({ page }) => {
  const main = await openProjects(
    page,
    projects.map((item) => (item.id === 'test' ? { ...item, description: 'Staging', is_enabled: false } : item)),
  )
  const recent = main.getByRole('button', { name: /Recent projects/ })
  await recent.click()
  await expect(main.getByRole('link', { name: 'Default', exact: true })).toHaveCount(0)
  await expect(main.getByRole('link', { name: 'omp', exact: true })).toBeVisible()
  await recent.click()
  await main.getByRole('button', { name: /Default project/ }).click()
  await main.getByRole('link', { name: /API Keys/ }).click()
  await expect(page).toHaveURL('/projects/default/api-keys')
  await page.goBack()
  await expect(main.getByRole('link', { name: 'omp', exact: true })).toHaveCount(0)
  await main.getByRole('button', { name: /Default project/ }).click()
  await main.getByRole('textbox', { name: 'Search projects' }).fill('ＴＥＳＴ staging')
  await expect(main.getByText('Disabled', { exact: true })).toBeVisible()
  await expect(main.getByRole('link', { name: /Available models/ })).toHaveAttribute('href', '/projects/test/models')
  await expect(main.getByRole('link', { name: /Connect clients/ })).toHaveAttribute('href', '/projects/test/connect')
  for (const [name, task] of [
    ['Available models', 'models'],
    ['Connect clients', 'connect'],
  ]) {
    await main.getByRole('link', { name: new RegExp(name) }).click()
    await expect(page).toHaveURL('/projects/test/' + task)
    await page.goBack()
    await expect(main.getByRole('textbox', { name: 'Search projects' })).toHaveValue('ＴＥＳＴ staging')
  }
  await main.getByText('Staging', { exact: true }).click()
  await expect(page).toHaveURL('/projects/test')
})

test('project summaries expose a native detail link and independent, named keyboard shortcuts', async ({ page }) => {
  await page.route('**/api/v1/stats/projects**', (route) => route.fulfill({ json: { data: [] } }))
  const main = await openProjects(
    page,
    projects.map((item) => ({ ...item, description: `${item.name} workspace` })),
  )
  const detail = main.getByRole('link', { name: 'omp', exact: true })
  await expect(detail).toHaveAttribute('href', '/projects/omp')
  await expect(detail).toHaveAccessibleDescription(/omp workspace/)

  await page.setViewportSize({ width: 320, height: 560 })
  await detail.focus()
  for (const [name, href] of [
    [/Usage.*omp/, /^\/projects\/omp\/stats\?start_at=\d+&end_at=\d+$/],
    [/API Keys.*omp/, '/projects/omp/api-keys'],
    [/Available models.*omp/, '/projects/omp/models'],
    [/Connect clients.*omp/, '/projects/omp/connect'],
  ] as const) {
    await page.keyboard.press('Tab')
    const shortcut = main.getByRole('link', { name })
    await expect(shortcut).toBeFocused()
    await expect(shortcut).toHaveAttribute('href', href)
  }
  await page.keyboard.press('Enter')
  await expect(page).toHaveURL('/projects/omp/connect')
  await page.goBack()
  await expect(page).toHaveURL('/projects')
})

test('one usage window separates reported zero from missing and deleted projects', async ({ page }) => {
  const requests: string[] = []
  page.on('request', (req) => {
    const { pathname } = new URL(req.url())
    if (/\/stats\/|\/models$/.test(pathname) && pathname.includes('/api/v1/')) requests.push(pathname)
  })
  await page.clock.setFixedTime(new Date('2026-12-15T00:03:00+08:00'))
  await page.route('**/api/v1/stats/projects**', (route) =>
    route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.project,
            project_id: 'omp',
            request_count: 0,
            hourly_requests: Array(24).fill(0),
            deleted: false,
          },
          {
            ...emptyStats.project,
            project_id: 'default',
            request_count: 15,
            hourly_requests: [5, ...Array(22).fill(0), 10],
            deleted: false,
            total_input_tokens: 27,
            total_output_tokens: 9,
            cache_read_tokens: 73,
            cache_write_tokens: 5,
          },
          { ...emptyStats.project, project_id: 'test', request_count: 51, deleted: true },
          {
            ...emptyStats.project,
            project_id: 'private',
            request_count: 150,
            hourly_requests: [150, ...Array(23).fill(0)],
            deleted: false,
          },
        ],
      },
    }),
  )
  const main = await openProjects(page)
  const zero = main.getByRole('link', { name: /Requests.*0.*omp/ })
  await expect(zero).toBeVisible()
  await expect(main.getByRole('link', { name: /Requests/ })).toHaveCount(2)
  const trend = main.getByRole('img', { name: 'Hourly requests, peak 10' })
  await expect(trend).toBeVisible()
  const activity = main.locator('[data-slot="project-activity"]')
  await expect(
    activity.filter({ has: page.getByRole('link', { name: /Requests.*Default/ }) }).locator('strong'),
  ).toHaveText(['15', '100', '9', '109'])
  await expect(
    activity
      .filter({ has: page.getByRole('link', { name: /Requests.*0.*omp/ }) })
      .getByRole('img', { name: 'Hourly requests, peak 0' }),
  ).toBeVisible()
  await expect(main.getByRole('img', { name: /Hourly requests/ })).toHaveCount(2)
  const bars = trend.locator('rect')
  await expect(bars).toHaveCount(24)
  const heights = await bars.evaluateAll((nodes) => nodes.map((bar) => bar.getBoundingClientRect().height))
  expect(heights[23]).toBeCloseTo(2 * heights[0])
  expect(Math.max(...heights.slice(1, 23))).toBeLessThan(heights[0])
  await page.setViewportSize({ width: 320, height: 780 })
  await expect(trend).toBeInViewport({ ratio: 1 })
  await expect(main.getByText('Private')).toHaveCount(0)
  await expect(main.getByRole('link', { name: /Usage.*test/ })).toBeVisible()
  expect(requests).toEqual(['/api/v1/stats/projects'])
  await zero.press('Enter')
  const end = Date.parse('2026-12-15T00:15:00+08:00')
  await expect(page).toHaveURL(`/projects/omp/stats?start_at=${end - 86400000}&end_at=${end}`)
})

test('project links stay usable while the activity summary loads and after a failure', async ({ page }) => {
  const pending = Promise.withResolvers<void>()
  let failed = true
  await page.route('**/api/v1/stats/projects**', async (route) => {
    await pending.promise
    return failed
      ? route.fulfill({ status: 503, json: { error: 'offline' } })
      : route.fulfill({
          json: { data: [{ ...emptyStats.project, project_id: 'test', request_count: 18, deleted: false }] },
        })
  })
  const main = await openProjects(page)
  const entry = main.getByRole('link', { name: 'test', exact: true })
  await expect(entry).toBeVisible()
  pending.resolve()
  const retry = main.getByRole('button', { name: 'Retry' })
  await expect(retry).toBeVisible()
  await expect(entry).toBeVisible()
  await expect(main.getByRole('link', { name: /Requests/ })).toHaveCount(0)
  failed = false
  await retry.click()
  await expect(main.getByRole('link', { name: /Requests.*18.*test/ })).toBeVisible()
  await expect(main.getByRole('img', { name: /Hourly requests/ })).toHaveCount(0)
})

test('a restricted identity never requests the instance activity summary', async ({ page }) => {
  let requested = false
  await page.route('**/api/v1/capabilities', (route) =>
    route.fulfill({ json: { data: { ...communityCapabilities, auth_mode: 'multi_user' } } }),
  )
  await page.route('**/api/v1/stats/projects**', (route) => {
    requested = true
    return route.fulfill({ json: { data: [] } })
  })
  const main = await openProjects(page)
  await main.getByRole('button', { name: /Recent projects/ }).click()
  await expect(main.getByRole('link', { name: /Usage.*omp/ })).toBeVisible()
  expect(requested).toBe(false)
})

test('name sorting and search follow the list to a narrow screen and back from a shortcut', async ({ page }) => {
  const main = await openProjects(page)
  const first = main.getByRole('link').first()
  await expect(first).toHaveAccessibleName('omp')
  await main.getByRole('button', { name: 'Sort', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Sort Name ascending' }).click()
  await expect(first).toHaveAccessibleName('Default')
  await main.getByRole('textbox').fill('t')
  for (const width of [1090, 920, 768, 500, 320]) {
    await page.setViewportSize({ width, height: 590 })
    await expect(first).toHaveAccessibleName('Default')
    await expect(main.getByRole('textbox')).toHaveValue('t')
    await expect(main.getByRole('button', { name: 'Create project' })).toBeVisible()
    expect(await main.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBe(true)
  }
  await main.getByRole('button', { name: 'Sort Name descending' }).click()
  await expect(first).toHaveAccessibleName('test')
  await main.getByRole('link', { name: /Available models.*test/ }).press('Enter')
  await expect(page).toHaveURL('/projects/test/models')
  await page.goBack()
  await expect(first).toHaveAccessibleName('test')
  await expect(main.getByRole('textbox')).toHaveValue('t')
})
