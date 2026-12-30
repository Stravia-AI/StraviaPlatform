import { expect, test, type Page } from '@playwright/test'
import { prepareApp, routePage } from './prepare-app'

const sample = ['Default', 'omp', 'test', 'StraviaRelease'].map((name, i) => ({
  name,
  id: name.toLowerCase(),
  is_default: i === 0,
  is_enabled: true,
  description: '',
  api_key_count: 1,
  rpm_limit: [23, null, null, 22][i],
  spend_limit: ['14.50', '30', null, null][i],
  spend: i === 1 ? { spent: '17', reset_at: null } : undefined,
  spend_available: i === 1 ? '13' : undefined,
  allow_all_models: true,
  model_ids: [],
  feature_overrides: {},
}))
const exhausted = {
  ...sample[1],
  id: 'closed',
  name: 'Closed',
  is_enabled: false,
  rpm_limit: 8,
  spend_limit: '9',
  spend: { spent: '9', reset_at: null },
  spend_available: '0',
}

test.use({ locale: 'zh-CN', timezoneId: 'Asia/Shanghai', colorScheme: 'dark', deviceScaleFactor: 1 })

async function openProjects(page: Page, projects = sample) {
  await prepareApp(page)
  await page.clock.setFixedTime(new Date('2026-12-15T00:03:00+08:00'))
  await page.addInitScript(() => {
    localStorage.setItem('stravia-locale', 'zh-CN')
    localStorage.setItem('stravia-sidebar-state', innerWidth < 768 ? 'collapsed' : 'expanded')
  })
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: projects, total: projects.length } } }),
  )
  await page.route('**/api/v1/projects/omp', (route) => route.fulfill({ json: { data: sample[1] } }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
  await page.goto('/admin/projects')
  await expect(page.getByRole('main').getByRole('link', { name: 'omp', exact: true })).toBeVisible({ timeout: 20000 })
}

async function capture(page: Page, name: string) {
  const dir = process.env.PROJECT_LAYOUT_SCREENSHOTS
  if (!dir) return
  await page.evaluate(() => document.fonts.ready)
  await page.screenshot({ path: `${dir}/${name}.png`, animations: 'disabled' })
}

test('project allocation distinguishes unrecorded spend, unlimited quotas, remaining credit and exhaustion', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await openProjects(page, [
    ...sample,
    exhausted,
    { ...sample[1], name: 'Fresh', id: 'fresh', spend: { spent: '0', reset_at: null }, spend_available: undefined },
  ])
  const main = page.getByRole('main')
  const row = (name: string) => main.getByRole('row').filter({ has: page.getByRole('link', { name, exact: true }) })
  await expect(row('omp')).toContainText('剩余 $13.00')
  await expect(row('Default')).toContainText('尚未记录')
  await expect(row('Default')).not.toContainText('$0.00')
  await expect(row('test')).toContainText('每分钟请求数：不限 · 不限')
  await expect(row('Closed')).toContainText('已耗尽')
  await expect(row('Closed')).toContainText('$0.00')
  await expect(row('Fresh')).toContainText('$0.00')
  await expect(row('Fresh')).toContainText('剩余 尚未记录')
  await expect(row('Fresh')).not.toContainText('已耗尽')
  await capture(page, 'state-admin-quotas')
})

test('currency failure hides amounts until retry confirms the display currency', async ({ page }) => {
  await prepareApp(page)
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: sample, total: sample.length } } }),
  )
  await page.route('**/api/v1/currency', (route) => route.fulfill({ status: 503, json: { error: 'Unavailable' } }))
  await page.goto('/admin/projects')
  const main = page.getByRole('main')
  await expect(main.getByRole('link', { name: 'omp', exact: true })).toBeVisible({ timeout: 20000 })
  await expect(main.getByText('自定义币种未能加载')).toBeVisible()
  await expect(main).not.toContainText('$')
  const custom = { symbol: '¥', usd_rate: '7', first_rate: '7', configured_at: '2026-12-01T00:00:00Z' }
  await page.route('**/api/v1/currency', (route) => route.fulfill({ json: { data: { custom } } }))
  await main.getByRole('button', { name: '重试' }).click()
  await expect(main).toContainText('剩余 ¥13.00')
})

for (const width of [1440, 390]) {
  test(`project row and menu have distinct actions at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 900 })
    await openProjects(page)
    const row = page
      .getByRole('main')
      .getByRole(width === 1440 ? 'row' : 'article')
      .filter({ hasText: 'omp' })
    const name = row.getByRole('link', { name: 'omp', exact: true })
    await name.hover()
    await expect(name).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')
    await expect(name.getByText('omp', { exact: true })).toHaveCSS('text-decoration-line', 'none')
    await row.getByRole('button').click()
    await expect(page.getByRole('menuitem', { name: '进入工作台' })).toBeVisible()
    await expect(page.getByRole('menuitem', { name: '编辑', exact: true })).toHaveCount(0)
    await expect(page).toHaveURL('/admin/projects')
    await page.keyboard.press('Escape')
    await row.click({ position: { x: 3, y: 12 } })
    await expect(page).toHaveURL('/admin/projects/omp')
  })
}

test('combined quota filters, sorting and allocation return keep the global project in scope', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await openProjects(page)
  const main = page.getByRole('main')
  const capped = main.getByRole('button', { name: '已设预算 2' })
  const rate = main.getByRole('button', { name: '已限速 1' })
  await expect(capped).toBeVisible()
  await capture(page, 'desktop-admin')
  await capped.click()
  await rate.click()
  await expect(main.getByRole('row').filter({ hasText: 'Default' })).toContainText('每分钟请求数：23 · $14.50')
  await expect(main.getByRole('link', { name: 'omp', exact: true })).toHaveCount(0)
  await rate.click()
  await main.getByRole('button', { name: '排序', exact: true }).click()
  await page.getByRole('menuitem', { name: '按名称升序排列' }).click()
  await expect(main.getByRole('row').filter({ hasText: 'omp' })).toContainText('每分钟请求数：不限 · $30.00')
  await main.getByRole('link', { name: 'omp', exact: true }).click()
  await expect(page).toHaveURL('/admin/projects/omp')
  await expect(main.getByRole('heading', { name: '编辑项目', level: 1 })).toBeVisible()
  await expect(main.getByLabel('名称', { exact: true })).toHaveValue('omp')
  await page.goBack()
  await expect(page).toHaveURL('/admin/projects')
  await expect(capped).toHaveAttribute('aria-pressed', 'true')
  await expect(main.getByRole('button', { name: '按名称降序排列' })).toBeVisible()
  await expect(main.getByRole('row').filter({ hasText: 'omp' })).toContainText('剩余 $13.00')
})

test('English: duplicate names keep the selected allocation and custom currency at narrow widths', async ({ page }) => {
  await prepareApp(page)
  await page.setViewportSize({ width: 320, height: 780 })
  const name = 'WorkspaceWithALongUnbrokenNameForResourceComparison'
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({
      json: {
        data: {
          items: [
            { ...sample[1], name, description: 'Sandbox' },
            { ...exhausted, name, description: 'Archive' },
          ],
          total: 2,
        },
      },
    }),
  )
  const custom = { symbol: '¥', usd_rate: '7', first_rate: '7', configured_at: '2026-12-01T00:00:00Z' }
  await page.route('**/api/v1/currency', (route) => route.fulfill({ json: { data: { custom } } }))
  await page.goto('/admin/projects')
  const main = page.getByRole('main')
  await main.getByRole('textbox', { name: 'Search projects' }).fill('ｗｏｒｋ sandbox')
  const match = main.getByRole('article')
  await expect(match).toContainText('¥13.00 left')
  await expect(match.getByRole('link', { name })).toHaveAttribute('href', '/admin/projects/omp')
  await expect(match.getByRole('button')).toBeInViewport()
  expect(await main.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBeTruthy()
})

test.describe('touch', () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true })
  test('sort and compare project usage without horizontal scrolling', async ({ page }) => {
    await openProjects(page)
    const main = page.getByRole('main')
    const omp = main.getByRole('article', { name: 'omp' }).or(main.getByRole('row').filter({ hasText: 'omp' }))
    await expect(omp).toContainText('剩余 $13.00')
    await capture(page, 'mobile-admin')
    await main.getByRole('button', { name: '排序', exact: true }).click()
    await page.getByRole('menuitem', { name: /按预算使用/ }).click()
    await expect(main.getByRole('article').first()).toHaveAccessibleName('omp')
    for (const width of [320, 500, 768, 920, 1090]) {
      await page.setViewportSize({ width, height: 760 })
      await expect(omp).toContainText('每分钟请求数：不限 · $30.00')
      await expect(omp.getByRole('button')).toBeInViewport()
      expect(await main.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBeTruthy()
    }
  })
})
