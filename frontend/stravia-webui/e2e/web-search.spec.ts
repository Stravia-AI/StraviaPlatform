import { settingResponse } from './prepare-app'
import { expect, test, type Page, type Request } from '@playwright/test'

import { prepareApp } from './prepare-app'

const copy = {
  'en-US': {
    pageTitle: 'Web search',
    fetchSection: 'Web fetch',
    fetchProxy: 'Fetch proxy',
    fetchProxyHint: 'Proxy used for built-in HTTP web reads and public URL downloads.',
    fieldHelp: 'More about this field',
    useSystemProxy: 'Use system proxy',
    noProxy: 'No proxy',
    loadFailed: 'Web fetch settings could not be loaded.',
    retry: 'Retry',
  },
  'zh-CN': {
    pageTitle: '联网搜索',
    fetchSection: '网页抓取',
    fetchProxy: '抓取代理',
    fetchProxyHint: '内置 HTTP 网页读取与公网 URL 下载使用的代理。',
    fieldHelp: '关于此字段',
    useSystemProxy: '使用系统代理',
    noProxy: '不使用代理',
    loadFailed: '无法加载网页抓取设置。',
    retry: '重试',
  },
} as const

function isCommercialOrLegacySourceRequest(request: Request): boolean {
  const path = new URL(request.url()).pathname
  return path.startsWith('/api/v1/ee/') || /\/api\/v1\/(license|commercial|web-provider)\b/.test(path)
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

test('web fetch proxy saves immediately, preserves provider lists, omits success toast, and persists on reload', async ({
  page,
}) => {
  let settings = {
    search_provider_ids: ['search-ext-1'],
    fetch_provider_ids: ['fetch-ext-1'],
    fetch_proxy_mode: 'system',
  }
  const updates: Array<Record<string, unknown>> = []

  await page.route('**/api/v1/settings/outbound_proxy', (route) =>
    route.fulfill({
      json: {
        data: settingResponse(route, { proxies: [{ id: 'proxy-tokyo', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }),
      },
    }),
  )
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: 'http://127.0.0.1:8888' } } }),
  )
  await page.route('**/api/v1/web-access/settings', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON() as typeof settings
      updates.push(input)
      settings = { ...input }
    }
    await route.fulfill({ json: { data: settings } })
  })

  await page.goto('/web-search')

  const fetchSection = page.locator('#web-fetch')
  await expect(fetchSection.getByRole('heading', { level: 2, name: 'Web fetch', exact: true })).toBeVisible()
  // 可选解释收进问号提示，不以常驻正文展示。
  await expect(fetchSection.getByText(copy['en-US'].fetchProxyHint)).toHaveCount(0)
  await fetchSection.getByRole('button', { name: copy['en-US'].fieldHelp }).click()
  await expect(page.locator('[data-slot="tooltip-content"]')).toContainText(copy['en-US'].fetchProxyHint)
  await page.keyboard.press('Escape')

  const proxySelect = page.getByRole('combobox', { name: 'Fetch proxy', exact: true })
  await expect(proxySelect).toContainText('Use system proxy')

  await proxySelect.click()
  await page.getByRole('option', { name: /Tokyo/ }).click()
  await expect
    .poll(() => updates)
    .toEqual([
      { search_provider_ids: ['search-ext-1'], fetch_provider_ids: ['fetch-ext-1'], fetch_proxy_mode: 'proxy-tokyo' },
    ])
  await expect(proxySelect).toContainText('Tokyo')
  // 点选立即生效：成功不弹 toast。
  await expect(page.locator('[data-sonner-toast]')).toHaveCount(0)

  await page.reload()
  await expect(proxySelect).toContainText('Tokyo')

  await proxySelect.click()
  await page.getByRole('option', { name: /No proxy/ }).click()
  await expect
    .poll(() => updates.at(-1))
    .toEqual({ search_provider_ids: ['search-ext-1'], fetch_provider_ids: ['fetch-ext-1'], fetch_proxy_mode: 'none' })
  await expect(proxySelect).toContainText('No proxy')
  await expect(page.locator('[data-sonner-toast]')).toHaveCount(0)
})

test('web search keeps a committed write locked across navigation and malformed GETs', async ({ page }) => {
  let state = 'initial'
  const writes: number[] = []
  await page.route('**/api/v1/web-search/config', (route) => {
    if (route.request().method() === 'PUT') {
      writes.push(route.request().postDataJSON().revision)
      state = 'broken'
      return route.fulfill({
        status: 500,
        json: { code: 'OPERATION_COMMITTED', message: 'Reload', commit_state: 'committed', retryable: false },
      })
    }
    if (state === 'broken') return route.fulfill({ json: { data: { enabled: false } } })
    return route.fulfill({
      json: {
        data: {
          enabled: true,
          revision: state === 'initial' ? 1 : 2,
          updated_at: '',
          backend: { kind: 'external', route_id: 'search' },
        },
      },
    })
  })
  await page.goto('/web-search')
  const toggle = page.getByRole('switch', { name: 'Enable web search' })
  await toggle.click()
  await expect(toggle).toBeDisabled()
  await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Global defaults' }).click()
  const section = page.getByRole('region', { name: 'Web search' })
  await section.getByRole('link', { name: 'Configure' }).click()
  await expect(toggle).toBeDisabled()
  const retry = page.getByRole('button', { name: 'Retry' }).first()
  await expect(retry).toBeVisible({ timeout: 23000 })
  state = 'valid'
  await retry.click()
  await expect(toggle).toBeEnabled()
  await toggle.click()
  await expect.poll(() => writes).toEqual([1, 2])
})

test('web fetch proxy locks while saving, rolls back on save failure, and recovers on retry', async ({ page }) => {
  let failSave = true
  let releaseSave: (() => void) | undefined
  let settings = {
    search_provider_ids: [] as string[],
    fetch_provider_ids: ['fetch-ext-1'],
    fetch_proxy_mode: 'system',
  }
  const updates: Array<Record<string, unknown>> = []

  await page.route('**/api/v1/settings/outbound_proxy', (route) =>
    route.fulfill({
      json: {
        data: settingResponse(route, { proxies: [{ id: 'proxy-tokyo', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }),
      },
    }),
  )
  await page.route('**/api/v1/web-access/settings', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON() as typeof settings
      updates.push(input)
      const deferred = Promise.withResolvers<void>()
      releaseSave = deferred.resolve
      await deferred.promise
      if (failSave) {
        await route.fulfill({ status: 503, json: { error: 'Fixture fetch proxy save unavailable' } })
        return
      }
      settings = { ...input }
    }
    await route.fulfill({ json: { data: settings } })
  })

  await page.goto('/web-search')
  const fetchSection = page.locator('#web-fetch')
  const proxySelect = page.getByRole('combobox', { name: 'Fetch proxy', exact: true })
  await expect(proxySelect).toContainText('Use system proxy')

  // 保存中显示待确认值并锁定控件，避免重复提交。
  await proxySelect.click()
  await page.getByRole('option', { name: /Tokyo/ }).click()
  await expect.poll(() => updates.length).toBe(1)
  await expect(proxySelect).toBeDisabled()
  await expect(proxySelect).toContainText('Tokyo')
  await expect(fetchSection.getByRole('status', { name: 'Saving fetch proxy' })).toBeVisible()

  // 保存失败后回到服务器确认值并显示内联破坏性错误提示。
  releaseSave?.()
  const alert = fetchSection.getByRole('alert')
  await expect(alert).toContainText('Request failed')
  await expect(proxySelect).toBeEnabled()
  await expect(proxySelect).toContainText('Use system proxy')

  // 再次选择即可恢复保存并清除错误提示。
  failSave = false
  await proxySelect.click()
  await page.getByRole('option', { name: /Tokyo/ }).click()
  await expect.poll(() => updates.length).toBe(2)
  releaseSave?.()
  await expect(alert).toHaveCount(0)
  await expect(proxySelect).toContainText('Tokyo')
})

test('web fetch settings recover from initial load failure without displaying an unchecked default', async ({
  page,
}) => {
  let unavailable = true

  await page.route('**/api/v1/settings/outbound_proxy', (route) =>
    route.fulfill({
      json: {
        data: settingResponse(route, { proxies: [{ id: 'proxy-tokyo', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }),
      },
    }),
  )
  await page.route('**/api/v1/web-access/settings', (route) =>
    route.fulfill(
      unavailable
        ? { status: 503, json: { error: 'Fetch settings temporarily unavailable' } }
        : { json: { data: { search_provider_ids: [], fetch_provider_ids: [], fetch_proxy_mode: 'proxy-tokyo' } } },
    ),
  )

  await page.goto('/web-search')
  const fetchSection = page.locator('#web-fetch')
  const alert = fetchSection.getByRole('alert')
  await expect(alert).toContainText(copy['en-US'].loadFailed)
  await expect(alert).toContainText('Request failed')
  await expect(page.locator('#web-fetch-proxy-mode')).toHaveCount(0)

  unavailable = false
  await alert.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(alert).toHaveCount(0)
  await expect(page.locator('#web-fetch-proxy-mode')).toContainText('Tokyo')
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`web search and web fetch render cleanly in ${locale} across desktop and 320px with zero CE commercial content`, async ({
    page,
  }) => {
    const text = copy[locale]
    const forbiddenRequests: string[] = []
    page.on('request', (request) => {
      if (isCommercialOrLegacySourceRequest(request)) forbiddenRequests.push(request.url())
    })
    await useLocale(page, locale)

    await page.setViewportSize({ width: 1440, height: 900 })
    await page.goto('/web-search')

    const header = page.getByRole('heading', { level: 1, name: text.pageTitle, exact: true })
    await expect(header).toBeVisible()
    const fetchSection = page.locator('#web-fetch')
    await expect(fetchSection.getByRole('heading', { level: 2, name: text.fetchSection, exact: true })).toBeVisible()
    const proxySelect = page.getByRole('combobox', { name: text.fetchProxy, exact: true })
    await expect(proxySelect).toContainText(text.useSystemProxy)

    // 48rem 设置列居中且 Web Fetch 控件右缘与设置列齐平。
    const remSize = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize))
    const fetchRowBox = (await fetchSection.locator('[data-slot="setting-row"]').first().boundingBox())!
    const headerBox = (await header.boundingBox())!
    const proxyBox = (await proxySelect.boundingBox())!
    expect(fetchRowBox.width).toBeLessThanOrEqual(48 * remSize + 1)
    expect(Math.abs(fetchRowBox.x - headerBox.x)).toBeLessThanOrEqual(1)
    expect(Math.abs(proxyBox.x + proxyBox.width - (fetchRowBox.x + fetchRowBox.width))).toBeLessThanOrEqual(1.5)

    // CE 零商业内容：不渲染任何扩展槽位、StraviaIris 或商业升级占位。
    await expect(page.locator('[data-extension-slot]')).toHaveCount(0)
    await expect(page.getByRole('main')).not.toContainText(/StraviaIris|Iris/i)
    await expectNoHorizontalOverflow(page)

    // 窄屏（390px / 320px）：无横向溢出且下拉框占满设置行宽。
    for (const width of [390, 320]) {
      await page.setViewportSize({ width, height: 844 })
      await expectNoHorizontalOverflow(page)
      const narrowRowBox = (await fetchSection.locator('[data-slot="setting-row"]').first().boundingBox())!
      const narrowProxyBox = (await proxySelect.boundingBox())!
      expect(Math.abs(narrowProxyBox.width - narrowRowBox.width)).toBeLessThanOrEqual(2)
    }

    expect(forbiddenRequests).toEqual([])
  })
}
