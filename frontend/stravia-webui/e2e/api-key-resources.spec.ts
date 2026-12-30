import { emptyStats } from './stats-fixtures'
import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test.use({
  locale: 'zh-CN',
  timezoneId: 'Asia/Shanghai',
  colorScheme: 'dark',
  deviceScaleFactor: 1,
  trace: 'off',
  screenshot: 'off',
})
const projects = ['Default', 'StraviaRelease', 'omp', 'test'].map((name, i) => ({
  id: name.toLowerCase(),
  name,
  is_default: i === 0,
  is_enabled: true,
}))
const keys = ['Desktop client', 'CI pipeline', 'Research agent', 'Mobile app'].map((name, i) => ({
  name,
  id: 'key-' + i,
  key: '',
  project_id: projects[i].id,
  project_name: projects[i].name,
  rpm_limit: [60, null, 120, 30][i],
  is_enabled: true,
}))
const activity = keys.map(({ id }, i) => ({
  ...emptyStats.apiKey,
  api_key_id: id,
  request_count: [829, 517, 442, 158][i],
  last_used_at: Date.parse('2026-12-14T23:45:00+08:00'),
}))

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.clock.setFixedTime(new Date('2026-12-15T00:03:00+08:00'))
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({ json: { data: { items: projects, total: projects.length } } }),
  )
  await page.route('**/api/v1/api-keys**', (route) => {
    const project = new URL(route.request().url()).searchParams.get('project_id')
    const items = keys.filter((key) => !project || key.project_id === project)
    return route.fulfill({ json: { data: { items, total: items.length } } })
  })
  await page.route('**/api/v1/stats/api-keys**', (route) => route.fulfill({ json: { data: activity } }))
})
for (const mobile of [false, true])
  test.describe(mobile ? 'mobile' : 'desktop', () => {
    test.use({ hasTouch: mobile, viewport: mobile ? { width: 390, height: 844 } : { width: 1440, height: 900 } })
    test('key search combines owner, name and rate scope without changing creation ownership', async ({ page }) => {
      await page.goto('/admin/api-keys')
      const search = page.getByRole('textbox', { name: '搜索密钥名称、所属项目' })
      await expect(page.getByText(/829.*23:45/).filter({ visible: true })).toBeVisible()
      const limited = page.getByRole('button', { name: '已限速 3' })
      await expect(limited).toBeVisible()
      await page.evaluate(() => document.fonts.ready)
      if (!mobile) {
        expect((await page.getByRole('group', { name: '搜索密钥名称、所属项目' }).boundingBox())?.height).toBe(32)
        // 工具栏首次测宽后从窄布局切到桌面布局，字体就绪不代表高度过渡已结束。
        await limited.evaluate(async (chip) => {
          await Promise.all(chip.getAnimations().map((animation) => animation.finished))
        })
        expect((await limited.boundingBox())?.height).toBe(26)
      }
      const dir = process.env.KEY_LAYOUT_OUTPUT
      if (dir) await page.screenshot({ path: dir + (mobile ? '/mobile-keys.png' : '/desktop-keys.png') })
      await search.fill('ＤＥＳＫ default')
      await expect(page.getByRole('button', { name: 'Desktop client', exact: true })).toBeVisible()
      await expect(page.getByRole('button', { name: '已限速 1' })).toBeVisible()
      await search.clear()
      await page.getByRole('combobox', { name: '所属项目' }).click()
      await page.getByRole('option', { name: 'omp' }).click()
      await page.getByRole('button', { name: '已限速 1' }).click()
      await search.fill('no-match-42')
      const clear = page.getByRole('button', { name: '清除搜索和筛选' })
      await expect(clear).toBeVisible()
      if (dir && mobile) await page.screenshot({ path: dir + '/state-keys-empty.png' })
      await page.getByRole('button', { name: '创建 API 密钥' }).click()
      await expect(page.getByRole('dialog').locator('#api-key-project')).toHaveText('omp')
      await page.keyboard.press('Escape')
      await clear.click()
      await expect(page.getByRole('button', { name: 'Research agent', exact: true })).toBeVisible()
      await expect(page.getByRole('button', { name: 'Desktop client', exact: true })).toHaveCount(0)
    })
  })

test('project key row opens the editor without a duplicate edit action in the menu', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.route('**/api/v1/api-keys/key-0?project_id=default', (route) => route.fulfill({ json: { data: keys[0] } }))
  await page.goto('/projects/default/api-keys')
  const row = page.getByRole('row').filter({ hasText: 'Desktop client' })
  await row.getByRole('button', { name: /更多操作/ }).click()
  await expect(page.getByRole('menu')).toBeVisible()
  await expect(page.getByRole('menuitem', { name: '编辑 API 密钥' })).toHaveCount(0)
  await page.keyboard.press('Escape')
  await row.getByText('每分钟请求数：60').click()
  await expect(page.getByRole('heading', { name: '编辑 API 密钥' })).toBeVisible()
})

test('a compact key summary keeps owner navigation and destructive actions independent', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 560 })
  const pending = Promise.withResolvers<void>()
  const calls: string[] = []
  await page.route('**/api/v1/api-keys/key-0', async (route) => {
    calls.push(route.request().method())
    if (calls.length === 1) {
      await pending.promise
      return route.fulfill({ status: 503, json: { error: 'Unavailable' } })
    }
    return route.fulfill({ json: { ok: true } })
  })
  await page.goto('/admin/api-keys')
  const main = page.getByRole('main')
  await expect(main.getByRole('link', { name: 'Default', exact: true })).toHaveAttribute('href', '/projects/default')
  await main.getByRole('button', { name: 'Desktop client 的更多操作' }).press('Enter')
  await page.getByRole('menuitem', { name: '删除 API 密钥…' }).click()
  const dialog = page.getByRole('alertdialog', { name: /Desktop client/ })
  const confirm = dialog.getByRole('button', { name: '删除 API 密钥' })
  await confirm.click()
  await expect(confirm).toBeDisabled()
  await page.keyboard.press('Enter')
  await page.keyboard.press('Escape')
  await expect(dialog.getByRole('button', { name: '取消' })).toBeDisabled()
  pending.resolve()
  await expect(confirm).toBeEnabled()
  await confirm.press('Enter')
  await expect(dialog).toBeHidden()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(page).toHaveURL('/admin/api-keys')
  expect(calls).toEqual(['DELETE', 'DELETE'])
})
test('authorized copy and menu do not open details; pasted secrets cannot find keys', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  const value = crypto.randomUUID()
  await page.route('**/api/v1/api-keys/key-0/reveal', (route) => route.fulfill({ json: { data: { key: value } } }))
  await page.route('**/api/v1/api-keys', (route) =>
    route.fulfill({ json: { data: { items: [{ ...keys[0], key_preview: '••••••••' }, keys[1]], total: 2 } } }),
  )
  await page.goto('/admin/api-keys')
  const copy = page.getByRole('button', { name: '复制 Desktop client 的 API 密钥' })
  await copy.press('Enter')
  await expect.poll(async () => (await page.evaluate(() => navigator.clipboard.readText())) === value).toBe(true)
  await expect(page.getByRole('button', { name: /复制 CI pipeline/ })).toHaveCount(1)
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await page.getByRole('button', { name: 'Desktop client 的更多操作' }).click()
  await expect(page.getByRole('menu')).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await page.getByRole('textbox', { name: '搜索密钥名称、所属项目' }).press('Control+v')
  await expect(page.getByText('没有匹配的结果').filter({ visible: true })).toBeVisible()
  expect(page.url().includes(value)).toBe(false)
  expect(
    await page.evaluate(() => JSON.stringify([localStorage, sessionStorage])).then((text) => text.includes(value)),
  ).toBe(false)
  await page.evaluate(() => navigator.clipboard.writeText(''))
})

test('history restores the page of each project key list, not the latest saved page', async ({ page }) => {
  const rows = Array.from({ length: 30 }, (_, i) => ({ ...keys[0], id: String(i), name: 'App ' + i }))
  await page.route('**/api/v1/api-keys?project_id=default', (route) =>
    route.fulfill({ json: { data: { items: rows, total: rows.length } } }),
  )
  await page.goto('/projects/default/api-keys')
  const last = page.getByRole('button', { name: 'App 29', exact: true })
  const nav = page.getByRole('navigation', { name: '主导航' })
  const pager = page.locator('[data-slot="data-table-paginator"]')
  await pager.getByText('2', { exact: true }).click()
  await expect(last).toBeVisible()
  await nav.locator('a[href="/projects/default/settings"]').click()
  await expect(page).toHaveURL('/projects/default/settings')
  await nav.locator('a[href="/projects/default/api-keys"]').click()
  await expect(last).toBeVisible()
  await pager.getByText('1', { exact: true }).click()
  await expect(last).toBeHidden()
  await page.goBack()
  await expect(page).toHaveURL('/projects/default/settings')
  await page.getByRole('button', { name: '后退' }).click()
  await expect(last).toBeVisible()
})

test('project keys match beyond the first page and respect the current owner when copying', async ({
  page,
  context,
}) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  const requests: URL[] = []
  page.on('request', (request) => {
    const url = new URL(request.url())
    if (url.pathname.includes('/api/v1/') && url.pathname.includes('/api-keys')) requests.push(url)
  })
  const rows = Array.from({ length: 26 }, (_, i) => ({ ...keys[0], id: String(i), name: 'App ' + i }))
  rows[25].key = crypto.randomUUID()
  await page.route('**/api/v1/api-keys?project_id=default', (route) =>
    route.fulfill({ json: { data: { items: rows, total: rows.length } } }),
  )
  await page.route('**/api/v1/api-keys/25/reveal?project_id=default', (route) => {
    rows.pop()
    return route.fulfill({ status: 404, json: { error: 'Not found' } })
  })
  await page.setViewportSize({ width: 320, height: 640 })
  await page.goto('/projects/default/api-keys')
  const last = page.getByRole('button', { name: 'App 25', exact: true })
  await page.getByRole('button', { name: '下一页' }).click()
  await expect(last).toBeVisible()
  await page.getByRole('button', { name: '上一页' }).click()
  await expect(last).toHaveCount(0)
  await page.getByRole('textbox', { name: '搜索密钥名称、所属项目' }).fill('App 25')
  await expect(last).toBeVisible()
  await page.evaluate(() => navigator.clipboard.writeText(''))
  const denied = page.waitForResponse('**/api/v1/api-keys/25/reveal?project_id=default')
  await page.getByRole('button', { name: '复制 App 25 的 API 密钥' }).click()
  await denied
  await expect(last).toHaveCount(0)
  await expect(page.getByText('无法复制 API 密钥。')).toHaveCount(0)
  await expect(page.getByRole('dialog')).toHaveCount(0)
  expect(await page.evaluate(async () => !(await navigator.clipboard.readText()))).toBe(true)
  expect(
    requests.every((url) => url.searchParams.get('project_id') === 'default' && !url.searchParams.has('search')),
  ).toBe(true)
  await page.setViewportSize({ width: 1090, height: 760 })
  await expect(last).toHaveCount(0)
})

test('activity distinguishes missing calls and unavailable statistics from expiry and disabled status', async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 })
  const rows = [{ ...keys[0], expires_at: '2026-11-01T00:00:00Z', is_enabled: false }]
  await page.route('**/api/v1/api-keys', (route) =>
    route.fulfill({ json: { data: { items: rows, total: rows.length } } }),
  )
  await page.route('**/api/v1/stats/api-keys**', (route) => route.fulfill({ json: { data: [] } }))
  await page.goto('/admin/api-keys')
  for (const text of ['近 24 小时未记录到调用', '已过期', '已禁用'])
    await expect(page.getByText(text, { exact: true }).filter({ visible: true })).toBeVisible()
  await page.route('**/api/v1/stats/api-keys**', (route) =>
    route.fulfill({ status: 503, json: { error: 'Unavailable' } }),
  )
  await page.reload()
  await expect(page.getByRole('button', { name: 'Desktop client', exact: true })).toBeVisible()
  await expect(page.getByText('近 24 小时活动不可用').filter({ visible: true }).first()).toBeVisible()
  await expect(page.getByText('近 24 小时未记录到调用')).toHaveCount(0)
})

test('long key names keep search and actions reachable when the work area narrows', async ({ page }) => {
  const name = 'Build-' + 'A'.repeat(130)
  await page.addInitScript(() => {
    localStorage.setItem('stravia-theme', 'light')
  })
  await page.route('**/api/v1/api-keys', (route) =>
    route.fulfill({ json: { data: { items: [{ ...keys[0], name, key_preview: '••••••••' }, keys[1]], total: 2 } } }),
  )
  await page.goto('/admin/api-keys')
  const search = page.getByRole('textbox', { name: '搜索密钥名称、所属项目' })
  await search.fill('build')
  const menu = page.getByRole('button', { name: name + ' 的更多操作' })
  const copy = page.getByRole('button', { name: '复制 ' + name + ' 的 API 密钥' })
  for (const width of [2560, 1920, 1090, 920, 768, 500, 320]) {
    await page.setViewportSize({ width, height: width === 320 ? 430 : 760 })
    await expect(search).toHaveValue('build')
    await expect(page.getByRole('button', { name: 'CI pipeline', exact: true })).toHaveCount(0)
    await expect(copy).toBeVisible()
    await menu.scrollIntoViewIfNeeded()
    await expect(menu).toBeInViewport({ ratio: 1 })
    expect(await menu.evaluate((node) => node.getBoundingClientRect().right <= innerWidth)).toBe(true)
  }
  await menu.click()
  await expect(page.getByRole('menuitem', { name: '禁用 API 密钥' })).toBeVisible()
})
