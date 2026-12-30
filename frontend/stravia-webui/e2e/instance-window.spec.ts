import { emptyStats } from './stats-fixtures'
import { expect, test, type Page } from '@playwright/test'
import { communityCapabilities, emptyInstanceWindow as empty, prepareApp } from './prepare-app'

const endpoint = '**/api/v1/instance-window'
const releaseAt = Date.UTC(2030, 4, 3, 23, 45, 2)
const full = { ...empty, total: 10_000, available: 0, earliest_release_at_ms: releaseAt }
const unlimited = { ...empty, total: 14_000, limit: null, available: null }

test.use({ timezoneId: 'Asia/Shanghai' })

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

async function enableExperiments(page: Page) {
  await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
}

async function capture(page: Page, name: string) {
  const main = page.getByRole('main')
  await expect.poll(() => main.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  await page.screenshot({ path: test.info().outputPath(name + '.png'), animations: 'disabled' })
}

for (const locale of ['en-US', 'zh-CN'] as const) {
  const zh = locale === 'zh-CN'
  const title = zh ? '实例滚动请求额度' : 'Instance rolling request quota'
  const learn = zh ? '了解 Stravia 专业版' : 'Learn about Professional Edition'
  const refresh = zh ? '刷新额度' : 'Refresh quota'
  const releaseTime = zh ? '5月4日 GMT+8 07:45:02' : 'May 4, 07:45:02 GMT+8'

  test(`instance quota keeps the total across limit changes and reports server recovery times (${locale})`, async ({
    page,
  }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    let snapshot: typeof empty | typeof full | typeof unlimited = empty
    await page.route(endpoint, (route) => route.fulfill({ json: snapshot }))
    await page.goto('/admin')
    const quota = page.getByRole('region', { name: title })
    const reload = quota.getByRole('button', { name: refresh })
    const label = zh ? '总请求数' : 'Total Requests'
    const alert = quota.getByRole('alert')
    await expect(quota).toContainText(`${label} 0 / 10,000`)
    await expect(quota).toContainText(zh ? '剩余 10,000 次' : 'Remaining: 10,000')
    await expect(quota).not.toContainText(/GMT|Invalid Date|最早|Earliest/)
    await expect(alert).toHaveCount(0)
    snapshot = { ...empty, total: 1237, available: 8763, earliest_release_at_ms: releaseAt }
    await reload.click()
    await expect(quota).toContainText(`${label} 1,237 / 10,000`)
    await expect(quota).toContainText(zh ? '剩余 8,763 次' : 'Remaining: 8,763')
    await expect(quota).toContainText(
      zh ? `最早 ${releaseTime} 有请求移出窗口` : `Earliest request leaves the window at ${releaseTime}`,
    )
    await expect(alert).toHaveCount(0)
    await capture(page, `usage-${locale}`)
    const help = quota.getByRole('button', { name: zh ? '关于此字段' : 'More about this field' })
    await help.click()
    const hint = page.locator('[data-slot="tooltip-content"]')
    await expect(hint).toContainText(zh ? '每实例 10,000 次' : '10,000 requests / rolling 24h per instance')
    await expect(hint).toContainText(
      zh ? '已受理后失败的请求同样计次' : 'Requests that fail after admission still count',
    )
    await page.keyboard.press('Escape')

    await page.setViewportSize({ width: 320, height: 720 })
    await capture(page, `usage-narrow-${locale}`)
    snapshot = full
    await reload.click()
    await expect(quota).toContainText(`${label} 10,000 / 10,000`)
    await expect(alert).toContainText(zh ? '24 小时滚动额度已用尽' : '24h rolling quota reached')
    await expect(alert).toContainText(
      zh
        ? `预计 ${releaseTime} 起可再次受理，不保证届时有余量`
        : `Expected to accept requests again from ${releaseTime}; capacity not guaranteed`,
    )
    await capture(page, `exhausted-${locale}`)

    snapshot = unlimited
    await reload.click()
    await expect(quota).toContainText(`${label} 14,000`)
    await expect(quota).toContainText(zh ? '不限' : 'Unlimited')
    await expect(quota).not.toContainText(/剩余|Remaining|GMT|10,000/)
    await expect(alert).toHaveCount(0)
    await capture(page, `unlimited-${locale}`)
    await help.click()
    await expect(hint).toContainText(zh ? '切换版本不清零' : 'switching editions does not reset it')
    await expect(hint).not.toContainText('10,000')
    await page.keyboard.press('Escape')

    snapshot = { ...full, total: 14_000, earliest_release_at_ms: Date.UTC(2030, 4, 4, 8, 22, 13) }
    await reload.click()
    await expect(quota).toContainText(`${label} 14,000 / 10,000`)
    await expect(quota).toContainText(zh ? '剩余 0 次' : 'Remaining: 0')
    await expect(alert).toContainText(
      zh ? '预计 5月4日 GMT+8 16:22:13 起可再次受理' : 'Expected to accept requests again from May 4, 16:22:13 GMT+8',
    )
    await expect(alert).not.toContainText(releaseTime)
    await capture(page, `over-limit-${locale}`)
  })

  for (const [reason, response] of Object.entries({
    'empty body': { body: '' },
    'missing version': { json: { ...empty, version: undefined } },
    'incorrect v1 window': { json: { ...empty, window_seconds: 3600 } },
  })) {
    test(`malformed 200 hides stale quota and polling recovers: ${reason} (${locale})`, async ({ page }) => {
      await page.clock.install()
      await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
      await page.setViewportSize({ width: 320, height: 720 })
      let requests = 0
      await page.route(endpoint, (route) => {
        requests++
        if (requests === 1) return route.fulfill({ json: full })
        if (requests === 2) return route.fulfill(response)
        return route.fulfill({ json: unlimited })
      })
      await page.goto('/admin')
      const quota = page.getByRole('region', { name: title })
      const reload = quota.getByRole('button', { name: refresh })
      const alert = quota.getByRole('alert')
      await expect(alert).toContainText(releaseTime)
      await reload.click()
      await expect(alert).toHaveText(zh ? '不可用' : 'Unavailable')
      await expect(quota).not.toContainText(/10,000|GMT|剩余|Remaining/)
      await expect(reload).toBeEnabled()
      if (reason === 'empty body') await capture(page, `malformed-${locale}`)
      await page.clock.fastForward(60_001)
      await expect(quota).toContainText('14,000')
      await expect(quota).toContainText(zh ? '不限' : 'Unlimited')
      await expect(alert).toHaveCount(0)
      if (reason === 'empty body') await capture(page, `recovered-${locale}`)
    })
  }

  test(`failed refresh drops the previous balance and distinguishes clock protection (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    let code = ''
    await page.setViewportSize({ width: 320, height: 720 })
    await page.route(endpoint, (route) => route.fulfill(code ? { status: 503, json: { code } } : { json: empty }))
    await page.goto('/admin')
    const quota = page.getByRole('region', { name: title })
    const reload = quota.getByRole('button', { name: refresh })
    await expect(quota).toContainText('10,000')
    code = 'instance_window_unavailable'
    await reload.click()
    await expect(quota.getByRole('alert')).toContainText(zh ? '请检查本地存储后重试' : 'Check local storage and retry')
    await expect(quota).not.toContainText('10,000')
    code = 'instance_clock_anomaly'
    await reload.click()
    await expect(quota.getByRole('alert')).toContainText(zh ? '请先校准主机时间' : 'Sync the host time')
    await expect(quota.getByRole('alert')).toContainText(
      zh
        ? '需等待当前时间超过上次记录时间后再刷新（重启不会解除限制）'
        : 'last recorded time before refreshing (restarting does not clear this)',
    )
    await expect(quota).not.toContainText('10,000')
    await capture(page, `clock-anomaly-${locale}`)
    code = ''
    await reload.click()
    await expect(quota).toContainText('10,000')
    await expect(quota.getByRole('alert')).toHaveCount(0)
  })

  test(`CE edition notes are hidden by default in About and navigation (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    await page.goto('/admin/settings')
    await expect(page.getByText(zh ? '社区版' : 'Community Edition', { exact: true })).toBeVisible()
    await expect(page.getByRole('button', { name: learn })).toHaveCount(0)
    await page.goto('/account#experimental-features')
    await expect(page.locator('#experimental-features')).toContainText(learn)
  })

  test(`CE edition notes stay local in About, the compact rail and the mobile drawer (${locale})`, async ({ page }) => {
    await enableExperiments(page)
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    const unexpected: string[] = []
    await page.context().route('https://**/*', (route) => {
      unexpected.push(route.request().url())
      return route.abort()
    })
    page.on('request', (request) => {
      if (/\/api\/v1\/(instance-window|ee\/|license|commercial)/.test(request.url())) unexpected.push(request.url())
    })
    await page.goto('/admin/settings')
    const notes = page.getByRole('dialog', { name: learn })
    const about = page.getByRole('region', { name: zh ? '关于' : 'About', exact: true })
    await about.getByRole('button', { name: learn }).click()
    await expect(notes).toContainText(zh ? '社区版不能原地登录激活' : 'Community Edition cannot activate in place')
    await expect(notes.getByRole('button', { name: zh ? '官网' : 'Website' })).toHaveAttribute(
      'title',
      'https://www.stravia.cn/',
    )
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: zh ? '折叠导航' : 'Collapse navigation' }).click()
    const entry = page.getByRole('navigation').getByRole('button', { name: learn })
    await expect(entry.locator('span')).toBeHidden()
    await capture(page, `compact-${locale}`)
    await entry.press('Enter')
    await expect(notes).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(entry).toBeFocused()
    await page.setViewportSize({ width: 360, height: 720 })
    await page.getByRole('button', { name: zh ? '打开导航' : 'Open navigation' }).click()
    await entry.click()
    await expect(notes).toContainText(
      zh ? '需另装 Stravia 专业版' : 'installing Stravia Professional Edition separately',
    )
    await page.screenshot({ path: test.info().outputPath(`mobile-notes-${locale}.png`), animations: 'disabled' })
    await page.keyboard.press('Escape')
    await expect(entry).toBeFocused()
    expect(unexpected).toEqual([])
  })
}

test('non-admin and unknown authentication modes never load or render the local quota or edition actions', async ({
  page,
}) => {
  await enableExperiments(page)
  let requests = 0
  await page.route(endpoint, (route) => {
    requests++
    return route.fulfill({ json: full })
  })
  for (const auth_mode of ['multi_user', 'external', undefined]) {
    await page.route('**/api/v1/capabilities', (route) =>
      route.fulfill({ json: { ...communityCapabilities, auth_mode } }),
    )
    await page.goto('/admin')
    if (auth_mode) await expect(page.getByRole('button', { name: 'Personal menu' })).toContainText('playwright-admin')
    else await expect(page.getByRole('alert').filter({ hasText: "Couldn't load edition features" })).toBeVisible()
    await expect(page.getByText('Instance rolling request quota')).toHaveCount(0)
    await expect(page.getByRole('button', { name: 'Learn about Professional Edition' })).toHaveCount(0)
    await page.goto('/admin/settings')
    if (auth_mode) await expect(page.getByText('Community Edition', { exact: true })).toBeVisible()
    else await expect(page.getByRole('alert').filter({ hasText: "Couldn't load edition features" })).toBeVisible()
    await expect(page.getByRole('button', { name: 'Learn about Professional Edition' })).toHaveCount(0)
    expect(requests).toBe(0)
  }
})

test('permission changes invalidate the old reading and both CE actions', async ({ page }) => {
  await enableExperiments(page)
  let admin = true
  await page.route('**/api/v1/capabilities', (route) =>
    route.fulfill({ json: { ...communityCapabilities, auth_mode: admin ? 'single_admin' : 'multi_user' } }),
  )
  await page.route(endpoint, (route) => route.fulfill(admin ? { json: full } : { status: 403 }))
  await page.goto('/admin')
  await expect(page.getByText('24h rolling quota reached')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Learn about Professional Edition' })).toBeVisible()
  admin = false
  await page.getByRole('button', { name: 'Refresh quota' }).click()
  await expect(page.getByText('Instance rolling request quota')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Learn about Professional Edition' })).toHaveCount(0)
  await page.goto('/admin/settings')
  await expect(page.getByText('Community Edition', { exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Learn about Professional Edition' })).toHaveCount(0)
})

test('a commercial host without a limit still shows all requests and no CE prompts', async ({ page }) => {
  await enableExperiments(page)
  await page.route('**/api/v1/capabilities', (route) =>
    route.fulfill({ json: { ...communityCapabilities, edition: 'commercial', license_tier: 'pro' } }),
  )
  await page.route(endpoint, (route) => route.fulfill({ json: unlimited }))
  await page.route('**/api/v1/stats/overview?**', (route) =>
    route.fulfill({
      json: {
        data: {
          ...emptyStats.overview,
          total_requests: 13_579,
          terminal_request_count: 13_579,
          failed_request_count: 0,
        },
      },
    }),
  )
  await page.goto('/admin')
  const summary = page.getByRole('region', { name: 'Usage summary' })
  await expect(summary.getByRole('button', { name: 'Copy exact value (13,579)' })).toBeVisible()
  const quota = page.getByRole('region', { name: 'Instance rolling request quota' })
  await expect(quota).toContainText('Total Requests 14,000')
  await expect(quota).toContainText('Unlimited')
  await expect(page.getByText('24h rolling quota reached')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Learn about Professional Edition' })).toHaveCount(0)
  await page.goto('/admin/settings')
  await expect(page.getByText('Pro Edition', { exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Learn about Professional Edition' })).toHaveCount(0)
})

for (const [reason, snapshot] of Object.entries({
  'invalid version': { ...empty, version: '1' },
  'missing window length': { ...empty, window_seconds: undefined },
  'out-of-range release': { ...full, earliest_release_at_ms: 9e15 },
  'missing release at the limit': { ...full, earliest_release_at_ms: null },
  'missing release above the limit': { ...full, total: 14_000, earliest_release_at_ms: null },
  'missing release below the limit': { ...empty, total: 1, available: 9999 },
  'empty window with a release': { ...empty, earliest_release_at_ms: releaseAt },
  'unlimited with a release': { ...unlimited, earliest_release_at_ms: releaseAt },
  'unlimited with a balance': { ...unlimited, available: 0 },
  'missing balance': { ...full, available: null },
  'inconsistent balance': { ...full, available: 10 },
  'invalid total': { ...unlimited, total: -1 },
  'missing total': { ...empty, total: undefined },
})) {
  test(`invalid quota reading is unavailable: ${reason}`, async ({ page }) => {
    await page.route(endpoint, (route) => route.fulfill({ json: snapshot }))
    await page.goto('/admin')
    const quota = page.getByRole('region', { name: 'Instance rolling request quota' })
    await expect(quota.getByRole('alert')).toHaveText('Unavailable')
    await expect(quota).not.toContainText(/Total Requests|Remaining|Unlimited|Invalid Date|GMT/)
  })
}

for (const [reason, response] of Object.entries({
  'missing endpoint': { status: 404, body: 'Not Found' },
  'unsupported method': { status: 405 },
  'unsupported version': { json: { version: 2 } },
})) {
  test(`explicitly unsupported quota stays hidden without polling: ${reason}`, async ({ page }) => {
    await page.clock.install()
    let requests = 0
    await page.route(endpoint, (route) => {
      requests++
      return route.fulfill(requests === 1 ? { json: full } : response)
    })
    await page.goto('/admin')
    const quota = page.getByRole('region', { name: 'Instance rolling request quota' })
    await quota.getByRole('button', { name: 'Refresh quota' }).click()
    await expect(quota).toHaveCount(0)
    const nextOverview = page.waitForResponse('**/api/v1/stats/overview?**')
    await page.clock.fastForward(60_001)
    await nextOverview
    expect(requests).toBe(2)
  })
}
