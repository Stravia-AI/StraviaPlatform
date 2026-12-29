import { emptyStats } from './stats-fixtures'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { expect, test as base, type Page, type Request } from '@playwright/test'

import { prepareApp, type PreferenceStore } from './prepare-app'

const test = base.extend<{ preferences: PreferenceStore }>({
  preferences: [
    async ({ page }, use) => {
      const preferences: PreferenceStore = new Map()
      await prepareApp(page, { preferences })
      await use(preferences)
    },
    { auto: true },
  ],
})

test('number scale follows the account across languages and updates open usage reports without reloading', async ({
  page,
  context,
  preferences,
}) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  const report = await context.newPage()
  await prepareApp(report, { preferences })
  await report.setViewportSize({ width: 1600, height: 950 })
  const data = {
    ...emptyStats.overview,
    total_requests: 90_000,
    terminal_request_count: 90_000,
    failed_request_count: 0,
    actual_cost: { amount: '0', known_count: 1, unknown_count: 0 },
    total_input_tokens: 2_481_119_926,
    total_output_tokens: 4,
    total_cache_read_tokens: 70,
    total_cache_write_tokens: 15,
    avg_duration_ms: 750,
    billing: { amount: '7.00', known_count: 1, unknown_count: 0 },
    currency: { kind: 'usd', symbol: '$' },
  }
  await report.route('**/api/v1/stats/overview**', (route) => route.fulfill({ json: { data } }))
  await report.route('**/api/v1/stats/api-keys**', (route) =>
    route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.apiKey,
            ...data,
            api_key_id: 'usage',
            cost: data.actual_cost,
            api_key_name: 'Usage',
            request_count: data.total_requests,
            cache_read_tokens: 70,
            cache_write_tokens: 15,
          },
        ],
      },
    }),
  )
  await page.goto('/account')
  const scale = page.getByRole('radiogroup', { name: 'Number scale preference' })
  await expect(scale.getByRole('radio', { name: 'International (K/M/B/T)' })).toBeChecked()
  await report.goto('/stats')
  const strip = report.locator('.route-metric-strip')
  const total = strip.getByRole('button', { name: 'Copy exact value (2,481,120,000)' })
  await expect(total).toHaveText('2.481B')
  await expect(strip).toContainText('$7.00')
  const row = report.getByRole('row').filter({ hasText: 'Usage' }).filter({ hasText: '90K' })
  await expect(row).toContainText('2.481B')
  await page.bringToFront()
  await scale.getByRole('radio', { name: 'Chinese (万/亿/万亿)' }).click()
  await expect(total).toHaveText('24.81亿')
  await expect(strip).toContainText('$7.00')
  await expect(report.locator('html')).toHaveAttribute('lang', 'en-US')
  await expect(report.getByRole('row').filter({ hasText: '9万' })).toContainText('24.81亿')
  await page.reload()
  await expect(scale.getByRole('radio', { name: 'Chinese (万/亿/万亿)' })).toBeChecked()
  await page.getByRole('radio', { name: '简体中文' }).click()
  await expect(strip.locator('.route-metric-strip__item > p:first-child')).toHaveText([
    '总请求数',
    '计费消费',
    '总成本',
    '总 Token',
    '输入',
    '输出',
    '缓存输入',
    '缓存输出',
    '平均延迟',
  ])
  await report.bringToFront()
  const input = strip.getByRole('button', { name: '复制精确值（2,481,119,911）' })
  await input.hover()
  await expect(report.getByText('精确值：2,481,119,911', { exact: true })).toBeVisible()
  await input.click()
  await expect.poll(() => report.evaluate(() => navigator.clipboard.readText())).toBe('2481119911')
  await page.bringToFront()
  await page.getByRole('radio', { name: '国际（K/M/B/T）' }).click()
  await expect(input).toHaveText('2.481B')
  await expect(report.locator('html')).toHaveAttribute('lang', 'zh-CN')
  await report.close()
})

test('saved paper and system mode match before and after the SPA loads', async ({ page }) => {
  await page.emulateMedia({ colorScheme: 'dark' })
  await page.addInitScript(() => {
    localStorage.setItem('stravia-palette', 'iris')
    localStorage.setItem('stravia-background', 'winter')
  })
  const { promise: gate, resolve: release } = Promise.withResolvers<void>()
  await page.route('**/*', async (route) => {
    if (route.request().resourceType() === 'script' && !route.request().url().endsWith('/appearance-init.js'))
      await gate
    await route.fallback()
  })
  const root = page.locator('html')
  let firstPaper: string
  try {
    await page.goto('/account', { waitUntil: 'commit' })
    await expect(root).toHaveAttribute('data-palette', 'indigo')
    await expect(root).toHaveAttribute('data-background', 'winter')
    await expect(root).toHaveCSS('color-scheme', 'dark')
    firstPaper = await root.evaluate((element) => getComputedStyle(element).backgroundColor)
    expect(firstPaper).not.toBe('rgba(0, 0, 0, 0)')
  } finally {
    release()
  }
  await expect(page.getByRole('radio', { name: 'Indigo' })).toBeChecked()
  await expect(page.getByRole('radio', { name: 'Winter' })).toBeChecked()
  await expect(page.locator('body')).toHaveCSS('background-color', firstPaper)
  await page.emulateMedia({ colorScheme: 'light' })
  await expect(root).toHaveCSS('color-scheme', 'light')
  await expect(page.locator('body')).not.toHaveCSS('background-color', firstPaper)
})

test('device surface and Ink survive reload without changing the account palette', async ({ page }) => {
  await page.goto('/account')
  await savePalette(page, 'Glaze', 'sky')
  const panel = page.locator('#appearance')
  await panel.getByRole('radio', { name: 'Mineral' }).click()
  await panel.getByRole('radio', { name: 'Ink' }).click()
  await page.reload()
  await expect(panel.getByRole('radio', { name: 'Ink' })).toBeChecked()
  await expect(page.locator('html')).toHaveAttribute('data-surface', 'mineral')
  await expect(page.locator('html')).toHaveAttribute('data-palette', 'ink')
  await savePalette(page, 'Dawn', 'steel')
  await expect(page.locator('html')).toHaveAttribute('data-palette', 'dawn')
})

test('keyboard choices persist on a narrow screen without changing the language or mode', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 740 })
  await page.emulateMedia({ reducedMotion: 'reduce' })
  await page.goto('/account')
  const panel = page.locator('#appearance')
  await panel.getByRole('radio', { name: 'Dark' }).click()
  await panel.getByRole('radio', { name: 'Dawn' }).press('ArrowRight')
  const sky = panel.getByRole('radio', { name: 'Glaze' })
  await expect(sky).toBeChecked()
  await expect(sky).toBeFocused()
  await expect(sky.locator('..')).toHaveCSS('outline-style', 'solid')
  await panel.getByRole('radio', { name: 'Winter' }).click()
  expect(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
  await panel.getByRole('radio', { name: '简体中文' }).click()
  await page.reload()
  for (const name of ['深色', '青釉', '冬日', '简体中文']) {
    await expect(panel.getByRole('radio', { name, exact: true })).toBeChecked()
  }
  await expect(page.locator('html')).toHaveAttribute('data-background', 'winter')
})

test('unknown preferences fall back and changes from other windows apply without a reload', async ({
  page,
  context,
}) => {
  await page.addInitScript(() => {
    localStorage.setItem('stravia-palette', 'constructor')
    localStorage.setItem('stravia-background', 'winter ')
    localStorage.setItem('stravia-theme', 'DARK')
  })
  await page.goto('/account')
  const root = page.locator('html')
  await expect(page.getByRole('radio', { name: 'System', exact: true })).toBeChecked()
  await expect(root).toHaveAttribute('data-palette', 'dawn')
  await expect(root).toHaveAttribute('data-background', 'none')
  const peer = await context.newPage()
  await peer.goto('/stravia-favicon.svg')
  await peer.evaluate(() => {
    localStorage.setItem('stravia-palette', 'iris')
    localStorage.setItem('stravia-background', 'winter')
  })
  await expect(page.getByRole('radio', { name: 'Indigo' })).toBeChecked()
  await expect(page.getByRole('radio', { name: 'Winter' })).toBeChecked()
  await peer.evaluate(() => localStorage.setItem('stravia-background', 'custom'))
  await expect(page.getByRole('radio', { name: 'None', exact: true })).toBeChecked()
  await peer.evaluate(() => {
    localStorage.removeItem('stravia-palette')
    localStorage.setItem('stravia-background', 'solid')
  })
  await expect(root).toHaveAttribute('data-palette', 'dawn')
  await expect(root).toHaveAttribute('data-background', 'none')
})

test('only the enabled winter scene loads, matching viewport and mode', async ({ page }) => {
  const scenes: string[] = []
  const requests = new Map<string, Request>()
  page.on('request', (request) => {
    const path = new URL(request.url()).pathname
    const scene = /\/(winter-(?:mobile-)?(?:light|dark))(?:[.-][\w-]+)?\.webp$/.exec(path)
    const name = scene?.[1]
    if (name) {
      scenes.push(name)
      requests.set(name, request)
    }
  })
  await page.setViewportSize({ width: 1920, height: 1080 })
  await page.goto('/projects/default/connect')
  await expect(page.getByRole('button', { name: 'Personal menu' })).toBeVisible()
  expect(scenes).toEqual([])
  await page.goto('/account')
  const panel = page.locator('#appearance')
  const preview = panel.locator('img')
  await preview.evaluate((image: HTMLImageElement) => image.decode())
  await expect(panel.getByRole('radio', { name: 'None' })).toBeChecked()
  expect(scenes).toEqual([])

  const expected: string[] = []
  async function expectScene(name: string) {
    expected.push(name)
    await expect.poll(() => scenes).toEqual(expected)
    const request = requests.get(name)!
    const response = await request.response()
    expect(response?.ok(), request.url()).toBe(true)
    const background = await page.getByRole('main').evaluate((el) => getComputedStyle(el).backgroundImage)
    expect(background).toContain(request.url())
    // Decode the bytes fetched by the shell, never a second request initiated by the test.
    const body = await response!.body()
    await page.evaluate(async (bytes) => {
      const image = new Image()
      image.src = 'data:image/webp;base64,' + bytes
      await image.decode()
    }, body.toString('base64'))
  }
  await panel.getByRole('radio', { name: 'Winter' }).click()
  await expectScene('winter-light')
  await panel.getByRole('radio', { name: 'Dark' }).click()
  await expectScene('winter-dark')
  await page.setViewportSize({ width: 390, height: 844 })
  await expectScene('winter-mobile-dark')
  await panel.getByRole('radio', { name: 'Light' }).click()
  await expectScene('winter-mobile-light')

  await panel.getByRole('radio', { name: 'None' }).click()
  await page.reload()
  await preview.evaluate((image: HTMLImageElement) => image.decode())
  await expect(panel.getByRole('radio', { name: 'None' })).toBeChecked()
  expect(scenes).toEqual(expected)
})

test('winter banner reaches the edge of the workspace and keeps scrolling content centered', async ({ page }) => {
  await page.setViewportSize({ width: 1024, height: 800 })
  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' })
  await page.addInitScript(() => {
    localStorage.setItem('stravia-background', 'winter')
    localStorage.setItem('stravia-sidebar-state', 'collapsed')
  })
  const scene = page.waitForResponse(/winter-mobile-dark.*\.webp$/)
  await page.goto('/admin/providers')
  const response = await scene
  await response.finished()
  const main = page.getByRole('main')
  await expect(main.getByRole('heading', { level: 1 })).toBeVisible()
  const thumb = page.locator('.shell-main + [data-scroll-area-scrollbar] [data-scroll-area-thumb]')
  await expect(thumb).toBeHidden()
  const short = (await main.locator('> div').boundingBox())!
  await page.goto('/admin/settings')
  await expect(page.locator('#currency')).toBeVisible()
  await expect(thumb).toBeVisible()
  const long = (await main.locator('> div').boundingBox())!
  expect([long.x, long.width]).toEqual([short.x, short.width])
  const frame = (await main.boundingBox())!
  const bar = (await thumb.boundingBox())!
  expect(bar.x).toBeGreaterThanOrEqual(long.x + long.width)
  expect(bar.x + bar.width).toBe(frame.x + frame.width)
  // 检查滑块透明外沿下的实际像素，避免只验证背景的 CSS 宽度。
  const strip = await page.screenshot({
    clip: { x: frame.x + frame.width - 2, y: frame.y + 16, width: 2, height: 56 },
    scale: 'css',
  })
  const hasDetail = await page.evaluate(async (png) => {
    const image = new Image()
    image.src = `data:image/png;base64,${png}`
    await image.decode()
    const ctx = document.createElement('canvas').getContext('2d')!
    ctx.drawImage(image, 0, 0)
    const pixels = ctx.getImageData(0, 0, image.width, image.height).data
    return pixels.some((value, i) => value !== pixels[i % 4])
  }, strip.toString('base64'))
  expect(hasDetail).toBe(true)

  await page.mouse.move(bar.x + bar.width / 2, bar.y + bar.height / 2)
  await page.mouse.down()
  await page.mouse.move(bar.x + bar.width / 2, bar.y + bar.height / 2 + 60, { steps: 4 })
  await page.mouse.up()
  await expect.poll(() => main.evaluate((node) => node.scrollTop)).toBeGreaterThan(0)
  await main.press('Home')
  await expect.poll(() => main.evaluate((node) => node.scrollTop)).toBe(0)
  for (const width of [1024, 390]) {
    await page.setViewportSize({ width, height: 650 })
    await expect
      .poll(() =>
        main.evaluate((node) => {
          const outer = node.getBoundingClientRect()
          const inner = node.firstElementChild!.getBoundingClientRect()
          node.scrollTop = node.scrollHeight
          return [
            inner.left - outer.left,
            outer.right - inner.right,
            node.scrollWidth - node.clientWidth,
            node.scrollTop > 0,
          ]
        }),
      )
      .toEqual([16, 16, 0, true])
  }
})

test('the scrollbar reaches the end after adding a winter banner to a long page', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 650 })
  await page.goto('/account')
  const main = page.getByRole('main')
  const thumb = page.locator('.shell-main + [data-scroll-area-scrollbar] [data-scroll-area-thumb]')
  await expect(thumb).toBeVisible()
  const initialHeight = (await thumb.boundingBox())!.height
  await main.getByRole('radio', { name: 'Winter' }).click()
  await expect.poll(async () => (await thumb.boundingBox())!.height).toBeLessThan(initialHeight)
  const bar = (await thumb.boundingBox())!
  const frame = (await main.boundingBox())!
  await page.mouse.move(bar.x + bar.width / 2, bar.y + bar.height / 2)
  await page.mouse.down()
  await page.mouse.move(bar.x + bar.width / 2, frame.y + frame.height - 1, { steps: 4 })
  await page.mouse.up()
  expect(await main.evaluate((node) => node.scrollHeight - node.clientHeight - node.scrollTop)).toBeLessThanOrEqual(1)
})

function contrastIssues(target: 'palette' | 'focus'): string[] {
  const style = getComputedStyle(document.documentElement)
  const canvas = document.createElement('canvas')
  canvas.width = canvas.height = 1
  const ctx = canvas.getContext('2d', { willReadFrequently: true })!
  const issues: string[] = []
  const luminance = (color: string, underlay?: string) => {
    ctx.clearRect(0, 0, 1, 1)
    if (underlay) {
      ctx.fillStyle = style.getPropertyValue('--' + underlay).trim()
      ctx.fillRect(0, 0, 1, 1)
    }
    ctx.fillStyle = color
    ctx.fillRect(0, 0, 1, 1)
    const rgb = ctx.getImageData(0, 0, 1, 1).data
    if (rgb[3] !== 255) issues.push('Not opaque: ' + color)
    const linear = (index: number) => {
      const value = rgb[index] / 255
      return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4
    }
    return linear(0) * 0.2126 + linear(1) * 0.7152 + linear(2) * 0.0722
  }
  function check(text: string, surface: string, minimum = 4.5) {
    const a = luminance(target === 'palette' ? style.getPropertyValue('--' + text).trim() : text)
    // 半透明选中底分别叠在内容纸面与侧栏上，按最终像素计算对比度。
    const underlay = surface === 'sidebar-accent' ? 'sidebar' : surface === 'accent' ? 'background' : undefined
    const b = luminance(target === 'palette' ? style.getPropertyValue('--' + surface).trim() : surface, underlay)
    const contrast = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05)
    if (contrast < minimum) issues.push(text + ' on ' + surface + ': ' + contrast.toFixed(2))
  }
  if (target === 'focus') {
    const button = document.activeElement!
    const outline = getComputedStyle(button)
    if (
      !button.matches(':focus-visible') ||
      outline.outlineStyle !== 'solid' ||
      parseFloat(outline.outlineWidth) <= 0
    ) {
      issues.push('Expected a solid visible keyboard outline')
    }
    check(outline.outlineColor, getComputedStyle(button.parentElement!).backgroundColor, 3)
    return issues
  }
  for (const surface of ['background', 'card', 'muted', 'sidebar']) {
    check('foreground', surface)
    check('muted-foreground', surface)
    check('ring', surface, 3)
  }
  for (const surface of ['primary', 'brand', 'accent', 'sidebar-accent', 'destructive']) {
    check(surface + '-foreground', surface)
  }
  for (const tone of ['warning', 'destructive', 'success']) {
    for (const surface of ['background', 'card', 'popover']) check(tone, surface)
  }
  check('input', 'background', 3)
  return issues
}

const firstWallpaper = readFileSync(
  fileURLToPath(new URL('../src/assets/backgrounds/winter-preview.webp', import.meta.url)),
)
const secondWallpaper = readFileSync(
  fileURLToPath(new URL('../src/assets/backgrounds/winter-mobile-dark.webp', import.meta.url)),
)

async function savePalette(page: Page, label: string, palette: string) {
  const saved = page.waitForResponse(
    (response) =>
      response.url().endsWith('/account/preferences') &&
      response.request().method() === 'PUT' &&
      response.request().postDataJSON().palette === palette,
  )
  await page.locator('#appearance').getByRole('radio', { name: label }).click()
  expect((await saved).ok()).toBe(true)
}

test('a clean browser restores preferences on login, syncs on focus and isolates the next admin', async ({
  page,
  preferences,
  browser,
  baseURL,
}) => {
  await page.goto('/account')
  const panel = page.locator('#appearance')
  await panel.getByRole('radio', { name: 'Dark' }).click()
  await panel.getByRole('radio', { name: 'Glaze' }).click()
  await page.locator('#experimental-features-enabled').click()
  await panel
    .locator('input[type=file]')
    .setInputFiles({ name: 'lake.webp', mimeType: 'image/webp', buffer: firstWallpaper })
  const editor = page.getByRole('dialog', { name: 'Adjust background' })
  await editor.getByRole('textbox').fill('Evening lake')
  await editor.getByRole('radio', { name: 'Left', exact: true }).click()
  await editor.getByRole('slider', { name: 'Side highlight' }).press('ArrowLeft')
  await editor.getByRole('button', { name: 'Save' }).click()
  await expect(panel.getByRole('radio', { name: 'Evening lake' })).toBeChecked()
  await panel.getByRole('radio', { name: '简体中文' }).click()
  await expect.poll(() => preferences.get('playwright-admin')?.locale).toBe('zh-CN')

  const device = await browser.newContext({ baseURL, locale: 'en-US' })
  try {
    const other = await device.newPage()
    await prepareApp(other, { preferences, signedOut: true, seedBrowser: false })
    const menu = other.getByRole('button', { name: /^(Personal menu|个人菜单)$/ })
    async function signIn(username: string) {
      await other.locator('#admin-username').fill(username)
      await other.locator('input[autocomplete="current-password"]').fill('test-only-password')
      await other.locator('button[type="submit"]').click()
      await menu.click()
      await other.getByRole('menuitem', { name: /^(Personal settings|个人设置)$/ }).click()
      await expect(other.getByRole('main').getByText(username, { exact: true })).toBeVisible()
    }
    await other.goto('/login')
    await expect(other.locator('html')).toHaveAttribute('lang', 'en-US')
    await signIn('playwright-admin')
    const restored = other.locator('#appearance')
    for (const name of ['深色', '青釉', '简体中文', 'Evening lake']) {
      await expect(restored.getByRole('radio', { name, exact: true })).toBeChecked()
    }
    await expect(other.locator('#experimental-features-enabled')).toHaveAttribute('aria-checked', 'true')
    const preview = restored.locator('[data-scene="custom"] img')
    const bytes = await preview.evaluate(async (image: HTMLImageElement) => {
      await image.decode()
      const blob = await (await fetch(image.src)).blob()
      const { promise, resolve, reject } = Promise.withResolvers<string>()
      const reader = new FileReader()
      reader.onload = () => resolve(reader.result as string)
      reader.onerror = () => reject(reader.error)
      reader.readAsDataURL(blob)
      return promise
    })
    const uploaded = preferences.get('playwright-admin')!.image!
    expect(bytes).toBe(`data:${uploaded.mime};base64,${uploaded.data}`)
    await restored.getByRole('radio', { name: 'Evening lake' }).click()
    const adjusted = other.getByRole('dialog', { name: '调整背景' })
    await expect(adjusted.getByRole('radio', { name: '靠左' })).toBeChecked()
    await expect(adjusted.getByRole('slider', { name: '留白区域高亮' })).toHaveAttribute('aria-valuenow', '95')
    await adjusted.getByRole('button', { name: '取消' }).click()

    await panel.getByRole('radio', { name: 'Evening lake' }).click()
    const edit = page.getByRole('dialog', { name: '调整背景' })
    await edit.getByRole('textbox').fill('Sunset')
    await edit.getByRole('button', { name: '保存', exact: true }).click()
    await expect(panel.getByRole('radio', { name: 'Sunset' })).toBeChecked()
    await savePalette(page, '靛青', 'iris')
    const timeOrigin = await other.evaluate(() => {
      window.dispatchEvent(new Event('focus'))
      return performance.timeOrigin
    })
    await expect(restored.getByRole('radio', { name: '靛青' })).toBeChecked()
    await expect(restored.getByRole('radio', { name: 'Sunset' })).toBeChecked()
    expect(await other.evaluate(() => performance.timeOrigin)).toBe(timeOrigin)

    await menu.click()
    await other.getByRole('menuitem', { name: '退出登录' }).click()
    await expect(other).toHaveURL(/\/login$/)
    await signIn('another-admin')
    await expect(restored.getByRole('button', { name: /^(Upload image|上传图片)$/ })).toBeVisible()
    await expect(preview).toHaveCount(0)
    await expect(other.locator('html')).toHaveAttribute('data-background', 'none')
    await expect(other.locator('#experimental-features-enabled')).toHaveAttribute('aria-checked', 'false')
    expect(preferences.get('another-admin')?.image).toBeFalsy()
  } finally {
    await device.close()
  }
})

test('no idle polling; reconnect and returning to a visible page pull changed preferences', async ({
  page,
  preferences,
}) => {
  await page.clock.install()
  let reads = 0
  page.on('request', (request) => {
    if (request.method() === 'GET' && request.url().endsWith('/account/preferences')) reads++
  })
  await page.goto('/account')
  await savePalette(page, 'Glaze', 'sky')
  const account = preferences.get('playwright-admin')!
  const initial = reads
  account.palette = 'iris'
  await page.clock.fastForward(60_000)
  await expect(page.getByRole('radio', { name: 'Glaze' })).toBeChecked()
  expect(reads).toBe(initial)
  await page.evaluate(() => window.dispatchEvent(new Event('online')))
  await expect(page.getByRole('radio', { name: 'Indigo' })).toBeChecked()
  account.experimental = true
  await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')))
  await expect(page.locator('#experimental-features-enabled')).toHaveAttribute('aria-checked', 'true')
})

test('background verification waits for the image and hides failures', async ({ page, preferences }) => {
  await page.goto('/account')
  const panel = page.locator('#appearance')
  const upload = panel.getByRole('button', { name: 'Upload image' })
  await expect(upload).toBeEnabled()
  const started = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  const logs: string[] = []
  page.on('console', (message) => logs.push(message.text()))
  await page.route('**/api/v1/account/preferences/background', async (route) => {
    started.resolve()
    await release.promise
    await route.fulfill({ status: 500, json: { error: 'private-background-error' } })
  })
  await page.route('**/api/v1/account/preferences', (route) => {
    if (route.request().method() !== 'PUT') return route.fallback()
    preferences.set('playwright-admin', {
      theme: 'dark',
      palette: 'iris',
      background: 'winter',
      experimental: true,
      locale: 'en-US',
      number_scale: 'international',
      custom: { name: 'Lake', revision: 'v2', position: 0, highlight: 100 },
      image: null,
    })
    return route.fulfill({ status: 409, json: { commit_state: 'none' } })
  })
  await panel
    .locator('input[type=file]')
    .setInputFiles({ name: 'lake.webp', mimeType: 'image/webp', buffer: firstWallpaper })
  await started.promise
  try {
    await expect(upload).toBeDisabled()
  } finally {
    release.resolve()
  }
  await expect(page.getByText('Could not sync your preferences')).toBeVisible()
  await expect(upload).toBeDisabled()
  expect(logs.join(' ')).not.toContain('private-background-error')
})

test('a stalled image download does not block other account preferences', async ({ page, preferences }) => {
  preferences.set('playwright-admin', {
    theme: 'dark',
    palette: 'iris',
    background: 'winter',
    experimental: true,
    locale: 'en-US',
    number_scale: 'international',
    custom: { name: 'Lake', revision: 'v1', position: 0, highlight: 100 },
    image: null,
  })
  const download = Promise.withResolvers<void>()
  await page.route('**/api/v1/account/preferences/background', async (route) => {
    await download.promise
    await route.fulfill({ status: 500, json: { error: 'Unavailable' } })
  })
  await page.goto('/account', { waitUntil: 'domcontentloaded' })
  try {
    await expect(page.getByRole('radio', { name: 'Winter' })).toBeChecked()
    await expect(page.getByRole('radio', { name: 'Indigo' })).toBeChecked()
    await savePalette(page, 'Glaze', 'sky')
  } finally {
    download.resolve()
  }
  await expect(page.getByText('Could not sync your preferences')).toBeVisible()
  await expect(page.getByRole('radio', { name: 'Glaze' })).toBeChecked()
})

test('a failed palette change restores the last saved choice and shows a retry message', async ({ page }) => {
  await page.goto('/account')
  const panel = page.locator('#appearance')
  await savePalette(page, 'Glaze', 'sky')
  await page.route('**/api/v1/account/preferences', (route) => {
    if (route.request().method() === 'PUT') {
      return route.fulfill({ status: 500, json: { error: 'Storage unavailable' } })
    }
    return route.fallback()
  })
  await panel.getByRole('radio', { name: 'Indigo' }).click()
  await expect(page.locator('[data-sonner-toast]')).toContainText('Could not save your preferences. Try again.')
  await expect(panel.getByRole('radio', { name: 'Glaze' })).toBeChecked()
  await expect(page.locator('html')).toHaveAttribute('data-palette', 'glaze')
})

test('a rejected image upload reports the account failure and leaves the previous choice selected', async ({
  page,
}) => {
  await page.goto('/account')
  const panel = page.locator('#appearance')
  await panel.getByRole('radio', { name: 'Winter' }).click()
  await page.route('**/api/v1/account/preferences', (route) => {
    const request = route.request()
    if (request.method() === 'PUT' && request.postDataJSON().custom) {
      return route.fulfill({ status: 500, json: { error: 'Storage unavailable' } })
    }
    return route.fallback()
  })
  await panel
    .locator('input[type=file]')
    .setInputFiles({ name: 'lake.webp', mimeType: 'image/webp', buffer: firstWallpaper })
  await expect(panel.getByRole('alert')).toHaveText('Could not save the background image to your account.')
  await expect(panel.getByRole('radio', { name: 'Winter' })).toBeChecked()
  await expect(panel.getByRole('button', { name: 'Upload image' })).toBeVisible()
})

test('custom backgrounds keep the chosen name across replacement, support removal and reject invalid input', async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/account')
  const panel = page.locator('#appearance')
  const root = page.locator('html')
  const wallpaper = page.getByRole('main')
  const fileInput = panel.locator('input[type="file"]')
  const editor = page.getByRole('dialog', { name: 'Adjust background' })
  const name = editor.getByRole('textbox', { name: 'Background name' })

  await expect(panel.getByRole('button', { name: 'Upload image' })).toBeVisible()
  await fileInput.setInputFiles({
    name: 'bad.svg',
    mimeType: 'image/svg+xml',
    buffer: Buffer.from('<svg xmlns="http://www.w3.org/2000/svg"></svg>'),
  })
  await expect(panel.getByRole('alert')).toHaveText('Use a PNG, JPEG, or WebP image up to 10 MiB.')
  await expect(root).toHaveAttribute('data-background', 'none')

  await fileInput.setInputFiles({ name: 'corrupt.png', mimeType: 'image/png', buffer: Buffer.from('not-a-png') })
  await expect(panel.getByRole('alert')).toContainText('Could not read that image')
  await expect(editor).toBeHidden()
  await expect(root).toHaveAttribute('data-background', 'none')

  await fileInput.setInputFiles({ name: 'scene.webp', mimeType: 'image/webp', buffer: firstWallpaper })
  await expect(name).toHaveValue('scene')
  await editor.getByRole('button', { name: 'Cancel' }).click()
  const customRadio = panel.getByRole('radio', { name: 'scene', exact: true })
  await expect(customRadio).toBeChecked()
  await expect(panel.getByRole('button', { name: 'Upload image' })).toHaveCount(0)
  await expect(root).toHaveAttribute('data-background', 'custom')
  await expect.poll(() => wallpaper.evaluate((el) => getComputedStyle(el).backgroundImage)).toContain('blob:')
  expect(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)

  await page.reload()
  await expect(customRadio).toBeChecked()
  await expect(root).toHaveAttribute('data-background', 'custom')
  await expect.poll(() => wallpaper.evaluate((el) => getComputedStyle(el).backgroundImage)).toContain('blob:')
  const reloadedBlobUrl = await root.evaluate((el) => el.style.getPropertyValue('--custom-scene'))
  const firstNaturalSize = await panel
    .locator('[data-scene="custom"] img')
    .evaluate((image: HTMLImageElement) => image.decode().then(() => [image.naturalWidth, image.naturalHeight]))

  await expect(editor).toBeHidden()
  await customRadio.click()
  await expect(name).toHaveValue('scene')
  await name.fill('   ')
  await expect(editor.getByRole('button', { name: 'Save' })).toBeDisabled()
  await name.fill('  Evening lake  ')
  await name.press('Enter')
  const renamed = panel.getByRole('radio', { name: 'Evening lake', exact: true })
  await expect(renamed).toBeChecked()
  await renamed.click()
  await name.fill('Discarded')
  await editor.getByRole('button', { name: 'Cancel' }).click()
  const discard = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  await discard.getByRole('button', { name: 'Keep editing' }).click()
  await expect(name).toHaveValue('Discarded')
  await name.press('Escape')
  await discard.getByRole('button', { name: 'Discard changes' }).click()
  await renamed.click()
  await expect(name).toHaveValue('Evening lake')
  const chooser = page.waitForEvent('filechooser')
  await editor.getByRole('button', { name: 'Replace image' }).click()
  await (await chooser).setFiles({ name: 'scene-2.webp', mimeType: 'image/webp', buffer: secondWallpaper })
  await expect(name).toHaveValue('Evening lake')
  await editor.getByRole('button', { name: 'Save' }).click()
  await expect.poll(() => root.evaluate((el) => el.style.getPropertyValue('--custom-scene'))).not.toBe(reloadedBlobUrl)
  await expect(customRadio).toHaveCount(0)

  await page.reload()
  await expect(renamed).toBeChecked()
  await expect(panel.locator('input[name="background"]')).toHaveCount(3)
  await expect(panel.getByRole('button', { name: 'Upload image' })).toHaveCount(0)
  const replacedNaturalSize = await panel
    .locator('[data-scene="custom"] img')
    .evaluate((image: HTMLImageElement) => image.decode().then(() => [image.naturalWidth, image.naturalHeight]))
  expect(replacedNaturalSize).not.toEqual(firstNaturalSize)

  await renamed.hover()
  await panel.getByRole('button', { name: 'Remove: Evening lake' }).click()
  await expect(page.getByRole('alertdialog')).toContainText(
    'This removes “Evening lake” from your account. The original file won’t change.',
  )
  await page.getByRole('alertdialog').getByRole('button', { name: 'Remove' }).click()
  await expect(panel.getByRole('radio', { name: 'None', exact: true })).toBeChecked()
  await expect(panel.getByRole('button', { name: 'Upload image' })).toBeVisible()
  await expect(root).toHaveAttribute('data-background', 'none')
  await expect.poll(() => root.evaluate((el) => el.style.getPropertyValue('--custom-scene'))).toBe('')
})

test('one custom slot syncs framing and deletion without replacing the selected built-in background', async ({
  page,
  context,
  preferences,
}) => {
  await page.setViewportSize({ width: 1600, height: 950 })
  await page.goto('/account')
  const peer = await context.newPage()
  await prepareApp(peer, { preferences })
  await peer.goto('/account')
  const panel = page.locator('#appearance')
  const custom = panel.getByRole('radio', { name: 'lake' })
  const none = panel.getByRole('radio', { name: 'None', exact: true })
  const upload = panel.getByRole('button', { name: 'Upload image' })
  const editor = page.getByRole('dialog', { name: 'Adjust background' })
  const offset = () =>
    page.getByRole('main').evaluate((main) => {
      const outer = main.getBoundingClientRect()
      const inner = main.firstElementChild!.getBoundingClientRect()
      return Math.round(inner.left + inner.right - outer.left - outer.right)
    })
  const chooser = page.waitForEvent('filechooser')
  await upload.click()
  await (await chooser).setFiles({ name: 'lake.webp', mimeType: 'image/webp', buffer: firstWallpaper })
  await expect(editor.getByRole('textbox', { name: 'Background name' })).toHaveValue('lake')
  await editor.getByRole('button', { name: 'Save' }).click()
  await expect(custom).toBeChecked()
  await expect(peer.getByRole('radio', { name: 'lake' })).toBeChecked()
  await expect(peer.getByRole('dialog', { name: 'Adjust background' })).toBeHidden()
  await expect(peer.getByRole('button', { name: 'Upload image' })).toHaveCount(0)
  const adjust = panel.getByRole('button', { name: 'Adjust background: lake' })
  await page.mouse.move(0, 0)
  await expect(adjust).toHaveCSS('pointer-events', 'none')
  await custom.press('Tab')
  await expect(adjust).toBeFocused()
  await expect(adjust).toHaveCSS('pointer-events', 'auto')
  await adjust.press('Enter')
  await editor.getByRole('radio', { name: 'Left', exact: true }).click()
  await editor.getByRole('slider', { name: 'Side highlight' }).press('ArrowLeft')
  await editor.getByRole('button', { name: 'Save' }).click()
  await expect.poll(offset).toBeLessThan(-150)
  await none.click()
  await expect.poll(offset).toBe(0)
  await expect(upload).toHaveCount(0)
  await custom.click()
  await expect.poll(offset).toBeLessThan(-150)
  await custom.click()
  await editor.getByRole('radio', { name: 'Right', exact: true }).click()
  await editor.getByRole('button', { name: 'Save' }).click()
  await expect.poll(offset).toBeGreaterThan(150)
  await page.reload()
  await expect(custom).toBeChecked()
  await expect.poll(offset).toBeGreaterThan(150)
  await custom.click()
  await expect(editor.getByRole('slider', { name: 'Side highlight' })).toHaveAttribute('aria-valuenow', '95')
  await editor.getByRole('radio', { name: 'Center', exact: true }).click()
  await editor.getByRole('button', { name: 'Cancel' }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
  await expect.poll(offset).toBeGreaterThan(150)
  await page.setViewportSize({ width: 320, height: 740 })
  await expect.poll(offset).toBe(0)
  expect(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
  await custom.click()
  await expect(editor.getByRole('textbox', { name: 'Background name' })).toHaveValue('lake')
  expect(await editor.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
  await editor.getByRole('button', { name: 'Cancel' }).click()
  const winter = panel.getByRole('radio', { name: 'Winter' })
  await winter.click()
  await expect(peer.getByRole('radio', { name: 'Winter' })).toBeChecked()
  await peer.getByRole('radio', { name: 'lake' }).hover()
  await peer.getByRole('button', { name: 'Adjust background: lake' }).click()
  const staleEditor = peer.getByRole('dialog', { name: 'Adjust background' })
  await staleEditor.getByRole('textbox').fill('Stale name')
  const remove = panel.getByRole('button', { name: 'Remove: lake' })
  const confirm = page.getByRole('alertdialog')
  await page.mouse.move(0, 0)
  await expect(remove).toHaveCSS('pointer-events', 'none')
  await custom.hover()
  await remove.click()
  await confirm.getByRole('button', { name: 'Cancel' }).click()
  await expect(custom).not.toBeChecked()
  await custom.hover()
  await remove.click()
  await confirm.getByRole('button', { name: 'Remove' }).click()
  await expect(custom).toHaveCount(0)
  await expect(winter).toBeChecked()
  await expect(upload).toBeVisible()
  await panel
    .locator('input[type=file]')
    .setInputFiles({ name: 'mountain.webp', mimeType: 'image/webp', buffer: secondWallpaper })
  await expect(editor.getByRole('textbox', { name: 'Background name' })).toHaveValue('mountain')
  await editor.getByRole('button', { name: 'Cancel' }).click()
  await expect(panel.getByRole('radio', { name: 'mountain' })).toBeChecked()
  await staleEditor.getByRole('button', { name: 'Save' }).click()
  await expect(staleEditor.getByRole('alert')).toBeVisible()
  await staleEditor.getByRole('button', { name: 'Cancel' }).click()
  await peer.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
  await expect(peer.getByRole('radio', { name: 'mountain' })).toBeChecked()
  await peer.reload()
  await expect(peer.getByRole('radio', { name: 'mountain' })).toBeChecked()
  await expect(peer.locator('input[name="background"]')).toHaveCount(3)
})

test('a legacy image stays local until saved and keeps its localized default name', async ({ page, preferences }) => {
  await page.goto('/stravia-favicon.svg')
  await page.evaluate(async (bytes) => {
    const blob = await (await fetch(`data:image/webp;base64,${bytes}`)).blob()
    const { promise, resolve, reject } = Promise.withResolvers<void>()
    const db = indexedDB.open('stravia-appearance', 1)
    db.onupgradeneeded = () => db.result.createObjectStore('backgrounds')
    db.onsuccess = () => {
      const tx = db.result.transaction('backgrounds', 'readwrite')
      tx.objectStore('backgrounds').put(blob, 'custom')
      tx.oncomplete = () => {
        db.result.close()
        resolve()
      }
      tx.onabort = () => reject(tx.error)
    }
    db.onerror = () => reject(db.error)
    await promise
    localStorage.setItem('stravia-background', 'custom')
  }, firstWallpaper.toString('base64'))
  await page.goto('/account')
  const old = page.getByRole('radio', { name: 'Custom', exact: true })
  await expect(old).toBeChecked()
  await expect(page.getByRole('button', { name: 'Upload image' })).toHaveCount(0)
  await expect(page.locator('#appearance input[type=file]')).toHaveCount(0)
  await old.click()
  const editor = page.getByRole('dialog', { name: 'Adjust background' })
  await editor.getByRole('radio', { name: 'Right', exact: true }).click()
  expect(preferences.get('playwright-admin')?.image).toBeFalsy()
  await editor.getByRole('button', { name: 'Save' }).click()
  await expect
    .poll(() => preferences.get('playwright-admin')?.image)
    .toEqual({ mime: 'image/webp', data: firstWallpaper.toString('base64') })
  await page.getByRole('radio', { name: '简体中文' }).click()
  await expect(page.getByRole('radio', { name: '自定义', exact: true })).toBeChecked()
})

test('a short, narrow password sheet keeps its last field and actions reachable after resize', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce', colorScheme: 'dark' })
  await page.goto('/account')
  await page.getByRole('button', { name: 'Edit Password', exact: true }).click()
  const sheet = page.getByRole('dialog', { name: 'Change password' })
  const heading = sheet.getByRole('heading', { name: 'Change password' })
  const last = sheet.getByLabel('Confirm password')
  const save = sheet.getByRole('button', { name: 'Save password', exact: true })
  const draft = '密碼-test'.repeat(12)
  await sheet.getByLabel('Current password').fill('current')
  await sheet.getByLabel('New password').fill(draft)
  await last.fill('different')
  await expect(save).toBeDisabled()
  await page.setViewportSize({ width: 320, height: 288 })
  const error = sheet.getByText('The passwords must match.')
  await error.scrollIntoViewIfNeeded()
  await expect(error).toBeInViewport({ ratio: 1 })
  await expect(heading).toBeInViewport({ ratio: 1 })
  await expect(save).toBeInViewport({ ratio: 1 })
  await last.fill(draft)
  await expect(last).toBeInViewport({ ratio: 1 })
  await expect(error).toHaveCount(0)
  await expect(save).toBeEnabled()
  await save.click({ trial: true })
  await expect(heading).toBeInViewport({ ratio: 1 })
  await page.setViewportSize({ width: 1280, height: 800 })
  await expect(last).toHaveValue(draft)
  const label = sheet.getByText('Confirm password', { exact: true })
  const bounds = (await label.boundingBox())!
  expect(bounds.y + bounds.height).toBeLessThanOrEqual((await last.boundingBox())!.y)
})

test('a long Chinese rule explanation stays beside its switch at 320px', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.emulateMedia({ reducedMotion: 'reduce' })
  await page.route('**/api/v1/reversible-redaction/rules', (route) =>
    route.fulfill({ json: { data: { rules: [], prefilter: '', filter: '' } } }),
  )
  await page.route('**/api/v1/reversible-redaction/discoveries?**', (route) =>
    route.fulfill({ json: { data: { items: [], next_cursor: null } } }),
  )
  await page.goto('/reversible-redaction')
  await page.getByRole('tab', { name: /现有规则/ }).click()
  await page.getByRole('button', { name: '添加自定义规则' }).click()
  const sheet = page.getByRole('dialog', { name: '添加自定义规则' })
  const toggle = sheet.getByRole('switch', { name: '启用此规则' })
  await expect(toggle).toBeChecked()
  await page.setViewportSize({ width: 320, height: 520 })
  await toggle.click()
  await expect(toggle).not.toBeChecked()
  const help = sheet.getByText(/^停用或删除此规则/)
  await help.scrollIntoViewIfNeeded()
  await expect(help).toBeInViewport({ ratio: 1 })
  await expect(toggle).toBeInViewport({ ratio: 1 })
  const text = (await help.boundingBox())!
  const control = (await toggle.boundingBox())!
  expect(text.x + text.width).toBeLessThanOrEqual(control.x)
  await expect(sheet.getByRole('button', { name: '添加规则' })).toBeInViewport({ ratio: 1 })
})

test('provider actions start at the leading edge and split across the next step', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' })
  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  const sheet = page.getByRole('dialog')
  const cancel = sheet.getByRole('button', { name: 'Cancel', exact: true })
  await expect(cancel).toBeVisible()
  const bounds = (await sheet.boundingBox())!
  const first = (await cancel.boundingBox())!
  expect(first.x).toBeLessThan(bounds.x + bounds.width / 4)
  await sheet.getByRole('button', { name: /^OpenAI Compatible / }).click()
  const back = sheet.getByRole('button', { name: 'Back', exact: true })
  await expect(back).toBeVisible()
  expect((await back.boundingBox())!.x).toBeCloseTo(first.x, 0)
  expect((await cancel.boundingBox())!.x).toBeGreaterThan(bounds.x + bounds.width / 2)
})

test('keyboard focus on a primary action has a solid contrasting outline', async ({ page }) => {
  await page.goto('/account')
  await page.locator('#credentials').getByRole('button', { name: 'Edit Password' }).click()
  const sheet = page.getByRole('dialog', { name: 'Change password' })
  await sheet.getByLabel('Current password').fill('current')
  await sheet.getByLabel('New password').fill('draft')
  await sheet.getByLabel('Confirm password').fill('draft')
  const save = sheet.getByRole('button', { name: 'Save password', exact: true })
  await expect(save).toBeEnabled()
  await sheet.getByRole('button', { name: 'Cancel' }).press('Tab')
  for (const colorScheme of ['light', 'dark'] as const) {
    await page.emulateMedia({ colorScheme })
    await expect(page.locator('html')).toHaveCSS('color-scheme', colorScheme)
    await expect(save).toBeFocused()
    await expect.poll(() => page.evaluate(contrastIssues, 'focus')).toEqual([])
  }
})

test('text, selection and focus stay legible in every palette and mode', async ({ page }) => {
  await page.goto('/account')
  const panel = page.locator('#appearance')
  for (const mode of ['Light', 'Dark']) {
    await panel.getByRole('radio', { name: mode, exact: true }).click()
    for (const surface of ['Slate', 'Mineral']) {
      await panel.getByRole('radio', { name: surface, exact: true }).click()
      for (const palette of [
        'Dawn',
        'Glaze',
        'Celadon',
        'Moss',
        'Daybreak',
        'Terracotta',
        'Camellia',
        'Indigo',
        'Ink',
      ]) {
        await panel.getByRole('radio', { name: palette }).click()
        const failures = await page.evaluate(contrastIssues, 'palette')
        expect(failures, mode + ' / ' + surface + ' / ' + palette).toEqual([])
      }
    }
  }
})
