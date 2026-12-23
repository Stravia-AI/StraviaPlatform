import { expect, test, type Page, type Request } from '@playwright/test'

import { communityCapabilities, prepareApp } from './prepare-app'

test('empty successful capabilities cannot label About as Professional Edition', async ({ page }) => {
  await useLocale(page, 'en-US')
  await page.route('**/api/v1/capabilities', (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', body: '' }),
  )
  await page.goto('/admin/settings')
  await expect(page.getByRole('alert').filter({ hasText: copy['en-US'].loadFailedTitle })).toBeVisible()
  const about = page.getByRole('region', { name: 'About', exact: true })
  await expect(about).toBeVisible()
  await expect(about).not.toContainText('Professional Edition')
})

const builtInNavigation = [
  '/admin',
  '/features',
  '/providers',
  '/allowances',
  '/models',
  '/projects',
  '/api-keys',
  '/logs',
  '/stats',
  '/vendor-plugins',
  '/workers',
  '/settings',
]

const copy = {
  'en-US': {
    settings: 'System settings',
    primaryNavigation: 'Primary navigation',
    openNavigation: 'Open navigation',
    providers: 'Providers',
    allowances: 'Allowance',
    allowanceTitle: 'Allowance overview',
    settingsSections: 'Settings sections',
    settingsGroups: ['General', 'Network', 'Data', 'Advanced'],
    loadFailedTitle: "Couldn't load edition features",
    loadFailedDescription: 'Navigation may be missing features of your edition until they load.',
    retry: 'Retry',
  },
  'zh-CN': {
    settings: '系统设置',
    primaryNavigation: '主导航',
    openNavigation: '打开导航',
    providers: '供应商',
    allowances: '额度',
    allowanceTitle: '额度总览',
    settingsSections: '设置分组',
    settingsGroups: ['通用', '网络', '数据', '高级'],
    loadFailedTitle: '无法加载版本功能',
    loadFailedDescription: '加载成功前，导航中可能缺少当前版本的功能。',
    retry: '重试',
  },
} as const

function isCommercialRequest(request: Request): boolean {
  const path = new URL(request.url()).pathname
  return path.startsWith('/api/v1/ee/') || /\/api\/v1\/(license|commercial)\b/.test(path)
}

async function expectNoHorizontalOverflow(page: Page): Promise<void> {
  await expect
    .poll(() =>
      page.evaluate(() => {
        const main = document.querySelector('.shell-main')
        return document.documentElement.scrollWidth <= innerWidth && (!main || main.scrollWidth <= main.clientWidth)
      }),
    )
    .toBe(true)
}

async function useLocale(page: Page, locale: keyof typeof copy): Promise<void> {
  await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
}

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`Community Edition keeps built-in navigation and settings without commercial API calls in ${locale}`, async ({
    page,
  }) => {
    const text = copy[locale]
    const commercialRequests: string[] = []
    page.on('request', (request) => {
      if (isCommercialRequest(request)) commercialRequests.push(request.url())
    })
    await useLocale(page, locale)
    await page.setViewportSize({ width: 1280, height: 800 })

    await page.goto('/admin/settings')
    await expect(page.getByRole('heading', { name: text.settings, exact: true })).toBeVisible()

    const navigation = page.getByRole('navigation', { name: text.primaryNavigation })
    await expect(navigation.getByRole('link', { name: text.settings, exact: true })).toBeVisible()
    const hrefs = await navigation
      .locator('a[href]')
      .evaluateAll((links) => links.map((link) => new URL((link as HTMLAnchorElement).href).pathname))
    expect(hrefs.filter((href) => !builtInNavigation.includes(href.replace(/^\/admin\//, '/')))).toEqual([])
    const providersIndex = hrefs.indexOf('/admin/providers')
    expect(hrefs.slice(providersIndex, providersIndex + 3)).toEqual([
      '/admin/providers',
      '/admin/allowances',
      '/admin/models',
    ])

    const settingsNav = page.getByRole('navigation', { name: text.settingsSections })
    await expect(settingsNav.getByRole('link')).toHaveText([...text.settingsGroups])

    await expect(page.locator('[data-slot="shell-notices"]')).toHaveCount(0)
    await expect(page.locator('[data-extension-slot]')).toHaveCount(0)
    await expect(page.locator('[data-extension-settings-group]')).toHaveCount(0)
    await expect(page.locator('#edition')).toHaveCount(0)
    await expectNoHorizontalOverflow(page)

    const providers = navigation.getByRole('link', { name: text.providers, exact: true })
    await providers.click()
    await expect(page).toHaveURL(/\/providers$/)
    await expect(page.locator('[data-slot="shell-notices"]')).toHaveCount(0)
    const allowances = navigation.getByRole('link', { name: text.allowances, exact: true })
    await allowances.click()
    await expect(page).toHaveURL('/admin/allowances')
    await expect(page.getByRole('heading', { name: text.allowanceTitle, exact: true })).toBeVisible()
    await expect(allowances).toHaveAttribute('aria-current', 'page')
    await expect(providers).not.toHaveAttribute('aria-current', 'page')

    await page.setViewportSize({ width: 390, height: 800 })
    await page.goto('/admin/settings')
    await expect(page.getByRole('heading', { name: text.settings, exact: true })).toBeVisible()
    await expect(page.locator('[data-slot="shell-notices"]')).toHaveCount(0)
    await expect(page.locator('[data-extension-slot]')).toHaveCount(0)
    await expectNoHorizontalOverflow(page)

    await page.getByRole('button', { name: text.openNavigation }).click()
    await page.getByRole('dialog').getByRole('link', { name: text.providers, exact: true }).click()
    await expect(page).toHaveURL(/\/providers$/)
    await expectNoHorizontalOverflow(page)
    expect(commercialRequests).toEqual([])
  })

  test(`capabilities failure shows a retryable error alert and recovers cleanly in ${locale}`, async ({ page }) => {
    const text = copy[locale]
    let failing = true
    let attempts = 0
    await useLocale(page, locale)
    await page.route('**/api/v1/capabilities', async (route) => {
      attempts += 1
      if (failing) {
        await route.fulfill({
          status: 500,
          json: { error: { code: 'INTERNAL_ERROR', message: 'capability provider unavailable' } },
        })
        return
      }
      await route.fulfill({ json: communityCapabilities })
    })

    await page.setViewportSize({ width: 390, height: 800 })
    await page.goto('/admin/settings')
    const failure = page.getByRole('alert').filter({ hasText: text.loadFailedTitle })
    await expect(failure).toBeVisible()
    await expect(failure).toContainText(text.loadFailedDescription)
    await expect(failure).not.toContainText('capability provider unavailable')
    await expectNoHorizontalOverflow(page)

    const failureBox = await failure.boundingBox()
    expect(failureBox!.x).toBeGreaterThanOrEqual(0)
    expect(failureBox!.x + failureBox!.width).toBeLessThanOrEqual(390)

    failing = false
    await failure.getByRole('button', { name: text.retry, exact: true }).click()
    await expect(failure).toHaveCount(0)
    await expect(page.locator('[data-slot="shell-notices"]')).toHaveCount(0)
    await expect(page.locator('[data-extension-slot]')).toHaveCount(0)
    expect(attempts).toBeGreaterThanOrEqual(2)
    await expect(page.getByRole('heading', { name: text.settings, exact: true })).toBeVisible()
    await expectNoHorizontalOverflow(page)
  })
}
