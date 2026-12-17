import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { expect, test, type Request } from '@playwright/test'

import { prepareApp } from './prepare-app'

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

test('saved paper and system mode match before and after the SPA loads', async ({ page }) => {
  await page.emulateMedia({ colorScheme: 'dark' })
  await page.addInitScript(() => {
    localStorage.setItem('stravia-palette', 'iris')
    localStorage.setItem('stravia-background', 'winter')
  })
  const { promise: gate, resolve: release } = Promise.withResolvers<void>()
  await page.route('**/*', async (route) => {
    if (route.request().resourceType() === 'script') await gate
    await route.fallback()
  })
  const root = page.locator('html')
  let firstPaper: string
  try {
    await page.goto('/account', { waitUntil: 'commit' })
    await expect(root).toHaveAttribute('data-palette', 'iris')
    await expect(root).toHaveAttribute('data-background', 'winter')
    await expect(root).toHaveCSS('color-scheme', 'dark')
    firstPaper = await root.evaluate((element) => getComputedStyle(element).backgroundColor)
    expect(firstPaper).not.toBe('rgba(0, 0, 0, 0)')
  } finally {
    release()
  }
  await expect(page.getByRole('radio', { name: 'Iris' })).toBeChecked()
  await expect(page.getByRole('radio', { name: 'Winter' })).toBeChecked()
  await expect(page.locator('body')).toHaveCSS('background-color', firstPaper)
  await page.emulateMedia({ colorScheme: 'light' })
  await expect(root).toHaveCSS('color-scheme', 'light')
  await expect(page.locator('body')).not.toHaveCSS('background-color', firstPaper)
})

test('keyboard choices persist on a narrow screen without changing the language or mode', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 740 })
  await page.emulateMedia({ reducedMotion: 'reduce' })
  await page.goto('/account')
  const panel = page.locator('#appearance')
  await panel.getByRole('radio', { name: 'Dark' }).click()
  await panel.getByRole('radio', { name: 'Steel blue' }).press('ArrowRight')
  const sky = panel.getByRole('radio', { name: 'Sky' })
  await expect(sky).toBeChecked()
  await expect(sky).toBeFocused()
  await expect(sky.locator('..')).toHaveCSS('outline-style', 'solid')
  await panel.getByRole('radio', { name: 'Winter' }).click()
  expect(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
  await panel.getByRole('radio', { name: '简体中文' }).click()
  await page.reload()
  for (const name of ['深色', '晴蓝', '冬日', '简体中文']) {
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
  await expect(root).toHaveAttribute('data-palette', 'steel')
  await expect(root).toHaveAttribute('data-background', 'none')
  const peer = await context.newPage()
  await peer.goto('/stravia-favicon.svg')
  await peer.evaluate(() => {
    localStorage.setItem('stravia-palette', 'iris')
    localStorage.setItem('stravia-background', 'winter')
  })
  await expect(page.getByRole('radio', { name: 'Iris' })).toBeChecked()
  await expect(page.getByRole('radio', { name: 'Winter' })).toBeChecked()
  await peer.evaluate(() => {
    localStorage.removeItem('stravia-palette')
    localStorage.setItem('stravia-background', 'solid')
  })
  await expect(root).toHaveAttribute('data-palette', 'steel')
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
    const background = await page.locator('main.shell-wallpaper').evaluate((el) => getComputedStyle(el).backgroundImage)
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
  // 背景图即使被裁掉也会报告正确的 CSS 宽度；在圆角下方检查实际绘制的右边缘是否整条纯色。
  const frame = (await main.boundingBox())!
  const strip = await page.screenshot({
    clip: { x: frame.x + frame.width - 6, y: frame.y + 16, width: 4, height: 56 },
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

  await page.goto('/admin/settings')
  await expect(page.locator('#currency')).toBeVisible()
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

function contrastIssues(target: 'palette' | 'focus'): string[] {
  const style = getComputedStyle(document.documentElement)
  const canvas = document.createElement('canvas')
  canvas.width = canvas.height = 1
  const ctx = canvas.getContext('2d', { willReadFrequently: true })!
  const issues: string[] = []
  const luminance = (color: string) => {
    ctx.clearRect(0, 0, 1, 1)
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
    const b = luminance(target === 'palette' ? style.getPropertyValue('--' + surface).trim() : surface)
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
  for (const surface of ['primary', 'accent', 'sidebar-accent', 'destructive']) {
    check(surface + '-foreground', surface)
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

test('custom background upload persists across reload, supports replace and remove, and rejects invalid files', async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/account')
  const panel = page.locator('#appearance')
  const root = page.locator('html')
  const wallpaper = page.locator('main.shell-wallpaper')
  const fileInput = panel.locator('input[type="file"]')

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
  await expect(root).toHaveAttribute('data-background', 'none')

  await fileInput.setInputFiles({ name: 'scene.webp', mimeType: 'image/webp', buffer: firstWallpaper })
  const customRadio = panel.getByRole('radio', { name: 'Custom', exact: true })
  await expect(customRadio).toBeChecked()
  await expect(root).toHaveAttribute('data-background', 'custom')
  await expect.poll(() => wallpaper.evaluate((el) => getComputedStyle(el).backgroundImage)).toContain('blob:')
  expect(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)

  await page.reload()
  await expect(panel.getByRole('radio', { name: 'Custom', exact: true })).toBeChecked()
  await expect(root).toHaveAttribute('data-background', 'custom')
  await expect.poll(() => wallpaper.evaluate((el) => getComputedStyle(el).backgroundImage)).toContain('blob:')
  const reloadedBlobUrl = await root.evaluate((el) => el.style.getPropertyValue('--custom-scene'))
  const firstNaturalSize = await panel
    .locator('[data-scene="custom"] img')
    .evaluate((image: HTMLImageElement) => image.decode().then(() => [image.naturalWidth, image.naturalHeight]))

  await fileInput.setInputFiles({ name: 'scene-2.webp', mimeType: 'image/webp', buffer: secondWallpaper })
  await expect.poll(() => root.evaluate((el) => el.style.getPropertyValue('--custom-scene'))).not.toBe(reloadedBlobUrl)
  await expect(panel.getByRole('radio', { name: 'Custom', exact: true })).toBeChecked()

  await page.reload()
  await expect(panel.getByRole('radio', { name: 'Custom', exact: true })).toBeChecked()
  const replacedNaturalSize = await panel
    .locator('[data-scene="custom"] img')
    .evaluate((image: HTMLImageElement) => image.decode().then(() => [image.naturalWidth, image.naturalHeight]))
  expect(replacedNaturalSize).not.toEqual(firstNaturalSize)

  await panel.getByRole('button', { name: 'Remove', exact: true }).click()
  await expect(panel.getByRole('radio', { name: 'None', exact: true })).toBeChecked()
  await expect(panel.getByRole('button', { name: 'Upload image' })).toBeVisible()
  await expect(root).toHaveAttribute('data-background', 'none')
  await expect.poll(() => root.evaluate((el) => el.style.getPropertyValue('--custom-scene'))).toBe('')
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
    for (const palette of ['Steel blue', 'Sky', 'Teal', 'Emerald', 'Amber', 'Coral', 'Rose', 'Iris']) {
      await panel.getByRole('radio', { name: palette }).click()
      const failures = await page.evaluate(contrastIssues, 'palette')
      expect(failures, mode + ' / ' + palette).toEqual([])
    }
  }
})
