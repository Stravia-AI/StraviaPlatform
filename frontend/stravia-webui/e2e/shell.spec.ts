import { expect, test, type Page } from '@playwright/test'

import { communityCapabilities, installDesktop, prepareApp } from './prepare-app'

const mobileTitlebarHeight = 44

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

test('the shell omits absent tenants and only shows account details outside single-admin mode', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/projects/default/connect')
  const scope = page
    .getByRole('navigation', { name: 'Breadcrumb' })
    .getByRole('button', { name: 'Switch project: Default', exact: true })
  await expect(scope).toHaveText('Default')
  const personal = page.getByRole('button', { name: 'Personal menu' })
  await expect(personal).toHaveText('')
  await expect(page.getByText('Global admin', { exact: true })).toHaveCount(0)
  await personal.press('Enter')
  const menu = page.getByRole('menu')
  await expect(menu.getByRole('menuitem')).toHaveText(['Personal settings', 'Sign out'])
  await expect(menu).not.toContainText(/playwright-admin|Global admin/)
  await page.keyboard.press('Escape')
  await expect(personal).toBeFocused()
  await scope.press('Enter')
  const detail = page.getByRole('dialog', { name: 'Switch project' })
  await expect(detail.getByRole('searchbox')).toBeFocused()
  await expect(detail).not.toContainText(/playwright-admin|Global admin|Standalone/)
  await page.keyboard.press('Escape')
  await expect(scope).toBeFocused()
  await page.route('**/api/v1/capabilities', (route) =>
    route.fulfill({ json: { ...communityCapabilities, auth_mode: 'external' } }),
  )
  await page.reload()
  await expect(personal).toContainText('playwright-admin')
  await personal.click()
  await expect(menu).toContainText('playwright-admin')
  await expect(page.getByText('Global admin', { exact: true })).toHaveCount(0)
  await page.keyboard.press('Escape')
  await expect(scope).toHaveText('Default')
  await scope.click()
  await expect(detail).toContainText('playwright-admin')
})

test('navigation shows the marketplace update count from the API', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.route('**/api/v1/plugin-marketplace', (route) =>
    route.fulfill({
      json: {
        data: {
          sources: [],
          entries: [],
          bundled: [],
          refreshing: false,
          update_count: 2,
          auto_updates: [],
          pending_auto_updates: [],
        },
      },
    }),
  )
  await page.goto('/admin/settings')
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const link = navigation.getByRole('link', { name: /Vendor plugins.*Update available.*2/i })
  await expect(link).toBeVisible()
  await expect(navigation.locator('a[href="/admin/vendor-plugins"]').locator('..')).toContainText('2')
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await expect(link).toHaveAttribute('aria-label', /Update available.*2/)
  await link.click()
  await expect(page).toHaveURL(/\/admin\/vendor-plugins$/)
  await expect(link).toHaveAttribute('aria-current', 'page')
})

test('current navigation stays highlighted without hover across routes and sidebar modes', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/projects/default/connect')
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const connect = navigation.locator('a[href="/projects/default/connect"]')
  const models = navigation.locator('a[href="/projects/default/models"]')

  for (const colorScheme of ['light', 'dark'] as const) {
    await page.emulateMedia({ colorScheme, reducedMotion: 'reduce' })
    await expect(page.locator('html')).toHaveClass(colorScheme === 'dark' ? /\bdark\b/ : /^(?!.*\bdark\b)/)
    await page.mouse.move(1000, 700)
    await expect(connect).toHaveAttribute('aria-current', 'page')
    await expect(connect).not.toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')
    await expect(models).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')
  }

  expect(await connect.evaluate((el) => getComputedStyle(el, '::before').content)).toBe('none')
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await expect(connect).not.toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')
  await models.hover()
  await expect(models).not.toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')
  await expect(models).not.toHaveCSS(
    'background-color',
    await connect.evaluate((el) => getComputedStyle(el).backgroundColor),
  )
  await models.click()
  await page.mouse.move(1000, 700)
  await expect(models).toHaveAttribute('aria-current', 'page')
  await expect(models).not.toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')
  await expect(connect).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')

  await page.setViewportSize({ width: 500, height: 800 })
  await page.getByRole('button', { name: 'Open navigation' }).click()
  await expect(page.getByRole('dialog').locator('a[href="/projects/default/models"]')).not.toHaveCSS(
    'background-color',
    'rgba(0, 0, 0, 0)',
  )
})

test('sidebar stays usable in expanded and compact modes', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/admin/settings')
  await expect(page.getByRole('heading', { name: 'System settings', exact: true })).toBeVisible()
  const firstLevelBreadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  await expect(firstLevelBreadcrumb.getByRole('link', { name: 'Global administration' })).toHaveAttribute(
    'href',
    '/admin',
  )
  await expect(firstLevelBreadcrumb.getByText('System settings')).toHaveAttribute('aria-current', 'page')

  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const main = page.getByRole('main')
  const expandedContent = await main.boundingBox()
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await expect(page.getByRole('button', { name: 'Expand navigation' })).toHaveAttribute('aria-expanded', 'false')
  await expect.poll(async () => (await main.boundingBox())!.width).toBeGreaterThan(expandedContent!.width)
  await expect(navigation.getByRole('link', { name: 'System settings', exact: true })).toHaveAttribute(
    'aria-current',
    'page',
  )
  const providerItem = navigation.getByRole('link', { name: 'Providers', exact: true })
  await expect(providerItem).toHaveAttribute('href', '/admin/providers')
  await providerItem.click()
  await expect(page).toHaveURL(/\/providers$/)
  await page.goBack()
  await expect(page).toHaveURL(/\/settings$/)
  await page.getByRole('button', { name: 'Expand navigation' }).click()
  await expect(page.getByRole('button', { name: 'Collapse navigation' })).toHaveAttribute('aria-expanded', 'true')
})

test('the compact rail centers the titlebar toggle, navigation and footer actions on the same axis', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1200, height: 540 })
  await page.goto('/projects/default/chat')
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const toggle = page.getByRole('button', { name: 'Expand navigation' })
  for (const name of ['Global administration', 'Project workspace']) {
    const destination = navigation.getByRole('link', { name, exact: true })
    await expect(destination).toBeVisible()
    await expect
      .poll(async () => {
        const rail = (await navigation.boundingBox())!
        const icons = navigation.locator('a > svg, button > svg').or(toggle.locator('svg'))
        return icons.evaluateAll(
          (elements, axis) =>
            elements.every((icon) => {
              const box = icon.getBoundingClientRect()
              return Math.abs(box.left + box.width / 2 - axis) <= 0.5
            }),
          rail.x + rail.width / 2,
        )
      })
      .toBe(true)
    await destination.click()
  }
})

test('sidebar preferences survive reloads and ignore shortcuts while editing', async ({ page }) => {
  await page.setViewportSize({ width: 900, height: 800 })
  await page.goto('/admin/settings?view=data')
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-sidebar-state'))).toBe('collapsed')
  await page.reload()
  await expect(page.getByRole('button', { name: 'Expand navigation' })).toBeVisible()

  const input = page.getByRole('main').locator('input:not([type="hidden"]):enabled').first()
  await input.focus()
  await page.keyboard.press('Control+k')
  await expect(page.getByRole('dialog', { name: 'Jump to page' })).toHaveCount(0)
  await page.keyboard.press('Control+b')
  await page.keyboard.press('Meta+b')
  await expect(input).toBeFocused()
  await expect(page.getByRole('button', { name: 'Expand navigation' })).toBeVisible()

  await page.getByRole('button', { name: 'Expand navigation' }).focus()
  await page.keyboard.press('Control+b')
  await expect(page.getByRole('button', { name: 'Collapse navigation' })).toBeVisible()
  await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-sidebar-state'))).toBe('expanded')
  await page.reload()
  await expect(page.getByRole('button', { name: 'Collapse navigation' })).toBeVisible()
  await page.getByRole('button', { name: 'Collapse navigation' }).focus()
  await page.keyboard.press('Meta+b')
  await expect(page.getByRole('button', { name: 'Expand navigation' })).toBeVisible()

  const link = page
    .getByRole('navigation', { name: 'Primary navigation' })
    .getByRole('link', { name: 'Models', exact: true })
  await link.focus()
  await page.keyboard.press('Control+b')
  await expect(link).toBeFocused()
  await page.keyboard.press('Meta+b')
  await expect(link).toBeFocused()
})

test('page jump follows the current workspace and excludes hidden pages', async ({ page }) => {
  await page.goto('/projects/default/connect')
  const jump = page.getByRole('button', { name: 'Jump to page' })
  await jump.focus()
  await page.keyboard.press('Control+k')
  const dialog = page.getByRole('dialog', { name: 'Jump to page' })
  const search = dialog.getByRole('combobox')
  await expect(search).toBeFocused()
  await search.fill('Providers')
  await expect(dialog.getByText('No matching pages.')).toBeVisible()
  await search.fill('available MODELS')
  await search.press('Enter')
  await expect(page).toHaveURL('/projects/default/models')
  await expect(dialog).toHaveCount(0)
  await page
    .getByRole('navigation', { name: 'Primary navigation' })
    .getByRole('link', { name: 'Global administration' })
    .click()
  await jump.click()
  await expect(search).toHaveValue('')
  await expect(dialog.getByRole('option', { name: 'Workers' })).toHaveCount(0)
  await dialog.getByRole('option', { name: 'Providers' }).click()
  await expect(page).toHaveURL('/admin/providers')
  await jump.press('Meta+k')
  await search.press('Escape')
  await expect(jump).toBeFocused()
  await page.setViewportSize({ width: 390, height: 844 })
  await jump.click()
  await expect(search).toBeFocused()
  await dialog.getByRole('option', { name: 'Models', exact: true }).click()
  await expect(page).toHaveURL('/admin/models')
})

test('mobile navigation closes on Escape and selection and restores its trigger', async ({ page }) => {
  await page.setViewportSize({ width: 767, height: 800 })
  await page.goto('/admin/settings')
  const trigger = page.getByRole('button', { name: 'Open navigation' })
  await trigger.click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toBeVisible()
  await expect(dialog.getByRole('link', { name: 'Project workspace', exact: true })).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await expect(trigger).toBeFocused()
  await trigger.click()
  await dialog.getByRole('link', { name: 'Models', exact: true }).click()
  await expect(page).toHaveURL(/\/models$/)
  await expect(dialog).toHaveCount(0)
  await expect(trigger).toBeFocused()
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  await trigger.click()
  await page.setViewportSize({ width: 768, height: 800 })
  await expect(dialog).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Collapse navigation' })).toBeVisible()
})

test.describe('mobile navigation', () => {
  test.use({ viewport: { width: 390, height: 660 }, isMobile: true, hasTouch: true })

  for (const path of ['/admin/settings', '/projects/default/connect']) {
    test(`the menu precedes the title and swiping left dismisses the drawer on ${path}`, async ({ page }) => {
      await page.goto(path)
      const bar = page.locator('.shell-titlebar')
      const trigger = bar.getByRole('button', { name: 'Open navigation' })
      const title = bar.getByRole('navigation', { name: 'Breadcrumb' })
      const back = bar.getByRole('button', { name: 'Go back' })
      const search = bar.getByRole('button', { name: 'Jump to page' })
      const more = bar.getByRole('button', { name: 'More actions' })
      await expect(title).toBeVisible()
      await expect(bar).toHaveCSS('height', `${mobileTitlebarHeight}px`)
      const items = [trigger, title, back, search, more]
      const boxes = await Promise.all(items.map((item) => item.boundingBox()))
      for (const [index, box] of boxes.entries()) {
        expect(box!.y + box!.height / 2).toBe(mobileTitlebarHeight / 2)
        if (items[index] !== title) {
          expect(box!.height).toBe(44)
          expect(box!.width).toBeGreaterThanOrEqual(44)
        }
      }
      expect(boxes[0]!.x).toBeLessThan(10)
      for (let i = 1; i < boxes.length; i++) {
        expect(boxes[i]!.x).toBeGreaterThanOrEqual(boxes[i - 1]!.x + boxes[i - 1]!.width)
      }

      const drawer = page.getByRole('dialog', { name: 'Primary navigation' })
      const cdp = await page.context().newCDPSession(page)
      const swipe = async (x: number, y: number, dx: number, dy: number) => {
        await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y }] })
        for (let i = 1; i <= 5; i++) {
          await cdp.send('Input.dispatchTouchEvent', {
            type: 'touchMove',
            touchPoints: [{ x: x + (dx * i) / 5, y: y + (dy * i) / 5 }],
          })
        }
        await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] })
      }
      await swipe(2, 250, 180, 0)
      await expect(drawer).toHaveCount(0)
      await trigger.tap()
      await expect(drawer).toBeVisible()
      await expect(drawer).toHaveCSS('opacity', '1')
      await swipe(75, 35, 100, 4)
      await swipe(175, 35, -25, 0)
      await expect(drawer).toBeVisible()
      const link = drawer.getByRole('link').first()
      const box = (await link.boundingBox())!
      await swipe(box.x + box.width - 30, box.y + box.height / 2, -130, 8)
      await expect(drawer).toHaveCount(0)
      await expect(page).toHaveURL(path)
      await expect(trigger).toBeFocused()
      if (path === '/admin/settings') {
        await trigger.tap()
        const content = drawer.locator('[data-sidebar="content"]')
        await expect(content).toBeVisible()
        await swipe(210, 440, -75, -220)
        await expect.poll(() => content.evaluate((node) => node.scrollTop)).toBeGreaterThan(0)
        await expect(drawer).toBeVisible()
      }
    })
  }

  function useLegacyHistory(page: Page) {
    return page.addInitScript(() => {
      Object.defineProperty(window, 'navigation', { value: undefined })
      Object.defineProperty(window, 'CloseWatcher', { value: undefined })
    })
  }

  for (const reload of [false, true]) {
    test(`legacy forward navigation dismisses the menu and keeps the return path (reload: ${reload})`, async ({
      page,
    }) => {
      await useLegacyHistory(page)
      await page.goto('/admin/settings')
      const trigger = page.getByRole('button', { name: 'Open navigation' })
      const drawer = page.getByRole('dialog', { name: 'Primary navigation' })
      await trigger.tap()
      await drawer.getByRole('link', { name: 'Models', exact: true }).tap()
      await expect(page).toHaveURL('/admin/models')
      await expect(drawer).toHaveCount(0)
      await page.goBack()
      await expect(page).toHaveURL('/admin/settings')
      if (reload) {
        await page.reload()
        await page.getByRole('banner').getByRole('button', { name: 'More actions' }).tap()
        await expect(page.getByRole('menuitem', { name: 'Go forward' })).toBeEnabled()
        await page.keyboard.press('Escape')
      }
      await trigger.tap()
      await expect(drawer).toBeVisible()
      await page.goForward()
      await expect(page).toHaveURL('/admin/models')
      await expect(drawer).toHaveCount(0)
      await page.goBack()
      await expect(page).toHaveURL('/admin/settings')
      await expect(drawer).toHaveCount(0)
    })
  }

  test('without CloseWatcher a temporary drawer is reusable but not a desktop forward page', async ({ page }) => {
    await page.addInitScript(() => Object.defineProperty(window, 'CloseWatcher', { value: undefined }))
    await enterFromOutside(page)
    const trigger = page.getByRole('button', { name: 'Open navigation' })
    const drawer = page.getByRole('dialog', { name: 'Primary navigation' })
    await trigger.tap()
    await drawer.getByRole('button', { name: 'Close navigation' }).tap()
    await expect(drawer).toHaveCount(0)
    await trigger.tap()
    await expect(drawer).toBeVisible()
    await page.goBack()
    await expect(drawer).toHaveCount(0)
    await expect(page).toHaveURL('/admin/settings')
    await page.setViewportSize({ width: 1280, height: 800 })
    await expect(page.getByRole('button', { name: 'Go forward', exact: true })).toBeDisabled()
    await page.goBack()
    await expect(page).toHaveURL(outside)
  })

  test('legacy back dismisses navigation without requesting a draft discard', async ({ page }) => {
    await useLegacyHistory(page)
    await page.route('**/api/v1/settings/log_retention_days', (route) =>
      route.fulfill({ json: { data: { revision: 0, setting: { key: 'log_retention_days', value: 7 } } } }),
    )
    await page.goto('/admin/settings?view=network')
    await page.getByRole('navigation', { name: 'Settings sections' }).getByRole('link', { name: 'Data' }).tap()
    const retention = page.locator('#log-retention')
    await expect(retention).toHaveValue('7')
    await retention.fill('30')
    await page.getByRole('button', { name: 'Open navigation' }).tap()
    const drawer = page.getByRole('dialog', { name: 'Primary navigation' })
    const discard = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
    await expect(drawer).toBeVisible()
    await page.evaluate(() => history.back())
    await expect(drawer).toHaveCount(0)
    await expect(discard).toHaveCount(0)
    await expect(page).toHaveURL('/admin/settings?view=data')
    await expect(retention).toHaveValue('30')
    await page.evaluate(() => history.back())
    await expect(discard).toBeVisible()
    await discard.getByRole('button', { name: 'Keep editing' }).tap()
    await expect(retention).toHaveValue('30')
    await page.evaluate(() => history.back())
    await discard.getByRole('button', { name: 'Discard changes' }).tap()
    await expect(page).toHaveURL('/admin/settings?view=network')
  })

  const outside = 'https://outside.example/'
  async function enterFromOutside(page: Page) {
    await page.route(outside, (route) => route.fulfill({ contentType: 'text/html', body: '<p>Outside</p>' }))
    await page.goto(outside)
    await page.goto('/admin/settings')
  }

  test('legacy back from a direct entry dismisses only the drawer, then leaves the site', async ({ page }) => {
    await useLegacyHistory(page)
    await enterFromOutside(page)
    const trigger = page.getByRole('button', { name: 'Open navigation' })
    const drawer = page.getByRole('dialog', { name: 'Primary navigation' })
    const length = await page.evaluate(() => history.length)
    for (const action of ['back', 'overlay', 'close', 'back']) {
      await trigger.tap()
      await expect(drawer).toBeVisible()
      if (action === 'back') await page.evaluate(() => history.back())
      else if (action === 'overlay') await page.touchscreen.tap(365, 300)
      else await drawer.getByRole('button', { name: 'Close navigation' }).tap()
      await expect(drawer).toHaveCount(0)
      await expect(page).toHaveURL('/admin/settings')
      await expect(trigger).toBeFocused()
      await expect(page.getByRole('button', { name: 'Go back', exact: true })).toBeDisabled()
    }
    expect(await page.evaluate(() => history.length)).toBe(length + 1)
    await page.goForward()
    await expect(drawer).toBeVisible()
    await drawer.getByRole('link', { name: 'System settings', exact: true }).tap()
    await expect(drawer).toHaveCount(0)
    await page.goBack()
    await expect(page).toHaveURL(outside)
  })

  for (const legacy of [false, true]) {
    test(`back dismisses the drawer and preserves forward history (legacy: ${legacy})`, async ({ page }) => {
      if (legacy) await useLegacyHistory(page)
      await page.goto('/admin/settings')
      const trigger = page.getByRole('button', { name: 'Open navigation' })
      const drawer = page.getByRole('dialog', { name: 'Primary navigation' })
      const back = page.getByRole('button', { name: 'Go back', exact: true })
      const initialLength = await page.evaluate(() => history.length)
      await trigger.tap()
      await drawer.getByRole('link', { name: 'Models', exact: true }).tap()
      await expect(drawer).toHaveCount(0)
      await expect(page).toHaveURL('/admin/models')
      await expect(back).toBeEnabled()
      for (let i = 0; i < 2; i++) {
        await trigger.tap()
        await expect(drawer).toBeVisible()
        await page.evaluate(() => history.back())
        await expect(drawer).toHaveCount(0)
        await expect(page).toHaveURL('/admin/models')
        await expect(back).toBeEnabled()
      }
      await page.goBack()
      await expect(page).toHaveURL('/admin/settings')
      await expect(back).toBeDisabled()
      await trigger.tap()
      await drawer.getByRole('button', { name: 'Close navigation' }).tap()
      await expect(drawer).toHaveCount(0)
      await trigger.tap()
      await expect(drawer).toBeVisible()
      await page.touchscreen.tap(365, 300)
      await expect(drawer).toHaveCount(0)
      expect(await page.evaluate(() => history.length)).toBe(initialLength + 1)
      await page.goForward()
      await expect(page).toHaveURL('/admin/models')
      await expect(drawer).toHaveCount(0)
      await back.tap()
      await expect(page).toHaveURL('/admin/settings')
    })
  }
})

test('history crosses modules one entry at a time and branches independently of breadcrumbs', async ({ page }) => {
  await page.goto('/admin/models/new')
  const nav = page.getByRole('navigation', { name: 'Primary navigation' })
  const back = page.getByRole('button', { name: 'Go back', exact: true })
  const forward = page.getByRole('button', { name: 'Go forward', exact: true })
  const parent = page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Models' })
  await expect(back).toBeDisabled()
  await expect(forward).toBeDisabled()
  await expect(parent).toHaveAttribute('href', '/admin/models')
  await nav.getByRole('link', { name: 'Providers', exact: true }).click()
  await expect(page).toHaveURL('/admin/providers')
  await nav.getByRole('link', { name: 'Projects', exact: true }).click()
  await expect(page).toHaveURL('/admin/projects')
  await page.keyboard.press('Alt+ArrowLeft')
  await expect(page).toHaveURL('/admin/providers')
  await expect(forward).toBeEnabled()
  await page.keyboard.press('Alt+ArrowRight')
  await expect(page).toHaveURL('/admin/projects')
  const cdp = await page.context().newCDPSession(page)
  const sideButton = async (button: 'back' | 'forward') => {
    for (const type of ['mousePressed', 'mouseReleased'] as const) {
      await cdp.send('Input.dispatchMouseEvent', { type, button, x: 400, y: 200, clickCount: 1 })
    }
  }
  await sideButton('back')
  await expect(page).toHaveURL('/admin/providers')
  await sideButton('back')
  await expect(back).toBeDisabled()
  await expect(page).toHaveURL('/admin/models/new')
  await sideButton('forward')
  await expect(page).toHaveURL('/admin/providers')
  await back.click()
  await expect(parent).toBeVisible()
  await parent.click()
  await expect(page).toHaveURL('/admin/models')
  await expect(forward).toBeDisabled()
  await back.click()
  await expect(page).toHaveURL('/admin/models/new')
  await expect(back).toBeDisabled()
})

test('older WebViews keep the same history boundaries across replacements and branches', async ({ page }) => {
  await page.addInitScript(() => Object.defineProperty(window, 'navigation', { value: undefined }))
  await page.goto('/projects/default/settings')
  const nav = page.getByRole('navigation', { name: 'Primary navigation' })
  const back = page.getByRole('button', { name: 'Go back', exact: true })
  const forward = page.getByRole('button', { name: 'Go forward', exact: true })
  await expect(back).toBeDisabled()
  await nav.getByRole('link', { name: 'Global administration' }).click()
  await expect(nav.getByRole('link', { name: 'Project workspace' })).toHaveAttribute(
    'href',
    '/projects/default/settings',
  )
  await nav.getByRole('link', { name: 'Models', exact: true }).click()
  await expect(page).toHaveURL('/admin/models')
  await back.click()
  await expect(page).toHaveURL('/admin')
  await expect(forward).toBeEnabled()
  await nav.getByRole('link', { name: 'Providers', exact: true }).click()
  await expect(forward).toBeDisabled()
  await back.click()
  await expect(page).toHaveURL('/admin')
  await back.click()
  await expect(page).toHaveURL('/projects/default/settings')
  await expect(back).toBeDisabled()
})

test.describe('macOS history shortcuts', () => {
  test.use({ userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15' })
  test('Command brackets traverse one step each', async ({ page }) => {
    await page.goto('/admin/models/new')
    await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Models' }).click()
    await expect(page).toHaveURL('/admin/models')
    await page.keyboard.press('Meta+[')
    await expect(page).toHaveURL('/admin/models/new')
    await page.keyboard.press('Meta+]')
    await expect(page).toHaveURL('/admin/models')
  })
})

test('history aligns with the panel through resizes, sidebar changes and long labels', async ({ page }) => {
  const name = 'A very long workspace name '.repeat(16).trim()
  await page.route('**/api/v1/projects/default', (route) =>
    route.fulfill({
      json: { data: { id: 'default', name, is_default: true, is_enabled: true, allow_all_models: true } },
    }),
  )
  await page.route('**/api/v1/capabilities', (route) =>
    route.fulfill({ json: { ...communityCapabilities, auth_mode: 'external' } }),
  )
  await page.goto('/projects/default/settings')
  const bar = page.locator('.shell-titlebar')
  const back = bar.getByRole('button', { name: 'Go back' })
  const jump = bar.getByRole('button', { name: 'Jump to page' })
  const toggle = bar.getByRole('button', { name: /^(Collapse|Expand) navigation/ })
  const checkLayout = async (width: number, collapsed: boolean) => {
    await page.setViewportSize({ width, height: 760 })
    await expect(bar.getByRole('button', { name: /Switch project: A very long/ })).toBeVisible()
    if (width >= 768) {
      await expect(toggle).toHaveAttribute('aria-expanded', String(!collapsed))
      await expect
        .poll(() => page.getByRole('main').evaluate((main) => main.getBoundingClientRect().left))
        .toBe(collapsed ? 48 : 256)
      await expect
        .poll(() =>
          back.evaluate((button) => {
            const main = document.querySelector('.shell-main')!
            return (
              button.getBoundingClientRect().left -
              main.getBoundingClientRect().left -
              parseFloat(getComputedStyle(main).paddingLeft)
            )
          }),
        )
        .toBe(0)
      expect((await back.boundingBox())!.width).toBe(32)
      expect((await back.locator('svg').boundingBox())!.width).toBe(16)
      expect((await bar.boundingBox())!.height).toBe(40)
    }
    await expect(jump).toHaveText(width >= 1056 ? 'Jump to page Ctrl K' : '')
    const layout = await bar.evaluate((node) => {
      const buttons = [...node.querySelectorAll('button, a, [data-slot="breadcrumb-page"]')].map((el) =>
        el.getBoundingClientRect(),
      )
      const center = node.getBoundingClientRect().height / 2
      return buttons.every(
        (box, i) =>
          box.left >= (buttons[i - 1]?.right ?? 0) &&
          box.right <= innerWidth &&
          Math.abs(box.top + box.height / 2 - center) < 1,
      )
    })
    expect(layout).toBe(true)
  }
  await checkLayout(1920, false)
  await toggle.click()
  await checkLayout(1440, true)
  await toggle.click()
  await checkLayout(1200, false)
  await checkLayout(900, false)
  await toggle.click()
  await checkLayout(768, true)
  await checkLayout(390, true)
  await checkLayout(320, true)
  await checkLayout(1440, true)
  await toggle.click()
  await checkLayout(1440, false)
  // 1440 物理像素在 150% 缩放下提供 960 CSS 像素。
  const cdp = await page.context().newCDPSession(page)
  await cdp.send('Emulation.setDeviceMetricsOverride', {
    width: 960,
    height: 600,
    deviceScaleFactor: 1.5,
    mobile: false,
  })
  await expect(toggle).toHaveAttribute('aria-expanded', 'true')
  await expect(jump).toHaveText('')
  await expect.poll(() => back.evaluate((button) => button.getBoundingClientRect().left)).toBe(272)
  await cdp.send('Emulation.clearDeviceMetricsOverride')
  await expect(toggle).toHaveAttribute('aria-expanded', 'true')
})

for (const platform of ['Macintosh', 'Windows NT 10.0', 'Linux']) {
  test.describe(platform, () => {
    test.use({ userAgent: `Mozilla/5.0 (${platform}) AppleWebKit/537.36` })
    test('desktop shell reserves native controls and leaves empty titlebar space draggable', async ({ page }) => {
      await installDesktop(page, {
        state: { status: 'ready', stage: 'desktop', progress: null, error: null, warnings: [], previousFailure: false },
      })
      await page.route('**/api/v1/auth/state', (route) =>
        route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
      )
      await page.setViewportSize({ width: 900, height: 680 })
      await page.goto('/admin/models/new')
      const bar = page.locator('.shell-titlebar')
      const toggle = bar.getByRole('button', { name: 'Collapse navigation' })
      const search = bar.getByRole('button', { name: 'Jump to page' })
      const close = bar.getByRole('button', { name: 'Close window' })
      await expect(toggle).toBeVisible()
      const mac = platform === 'Macintosh'
      expect((await toggle.boundingBox())!.x).toBe(216)
      await expect(close).toHaveCount(mac ? 0 : 1)
      const account = (await bar.getByRole('button', { name: 'Personal menu' }).boundingBox())!
      expect(account.x + account.width).toBe(900 - 8 - (mac ? 0 : 144))
      const back = (await bar.getByRole('button', { name: 'Go back' }).boundingBox())!
      expect(back.x).toBe((await page.getByRole('main').boundingBox())!.x + 16)
      const calls = () =>
        page.evaluate(() => {
          if (!('__desktopCalls' in window) || !Array.isArray(window.__desktopCalls))
            throw new Error('Missing desktop bridge')
          return window.__desktopCalls.filter((call): call is string => typeof call === 'string')
        })
      await search.click()
      await page.keyboard.press('Escape')
      expect(await calls()).not.toContain('plugin:window|start_dragging')
      await page.mouse.click((await search.boundingBox())!.x - 20, 20)
      await expect.poll(calls).toContain('plugin:window|start_dragging')
      await toggle.click()
      const expand = bar.getByRole('button', { name: 'Expand navigation' })
      await expect.poll(async () => (await expand.boundingBox())?.x).toBe(mac ? 88 : 8)
      await expect.poll(async () => (await page.getByRole('main').boundingBox())?.x).toBe(48)

      await page.setViewportSize({ width: 320, height: 640 })
      await expect(bar.getByRole('button', { name: 'Open navigation' })).toBeVisible()
      await expect(bar).toHaveCSS('height', `${mobileTitlebarHeight}px`)
      const boxes = await bar.locator('button, [data-slot="breadcrumb-page"]').evaluateAll((nodes) =>
        nodes.map((node) => {
          const { left, right, top, height } = node.getBoundingClientRect()
          return { left, right, top, height }
        }),
      )
      for (const [i, box] of boxes.entries()) {
        expect(box.left).toBeGreaterThanOrEqual(boxes[i - 1]?.right ?? (mac ? 80 : 0))
        expect(box.right).toBeGreaterThan(box.left)
        expect(box.right).toBeLessThanOrEqual(320)
        expect(box.top).toBeGreaterThanOrEqual(0)
        expect(box.top + box.height / 2).toBe(mobileTitlebarHeight / 2)
      }
      await search.click()
      await expect(page.getByRole('dialog', { name: 'Jump to page' }).getByRole('combobox')).toBeFocused()
    })
  })
}

test('nested breadcrumbs keep real parent destinations', async ({ page }) => {
  await page.goto('/admin/models/new')
  const breadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  const parent = breadcrumb.getByRole('link', { name: 'Models', exact: true })
  await expect(parent).toHaveAttribute('href', '/admin/models')
  await expect(breadcrumb.getByText('Create', { exact: true })).toHaveAttribute('aria-current', 'page')
  await parent.click()
  await expect(page).toHaveURL(/\/models$/)
  await page.goBack()
  await expect(page).toHaveURL(/\/models\/new$/)
})

test('settings groups use one in-page navigation instead of nesting another sidebar', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/admin/settings')

  const nav = page.getByRole('navigation', { name: 'Settings sections' })
  await expect(nav).toHaveCount(1)
  await expect(page.getByRole('button', { name: 'Select Settings section' })).toHaveCount(0)
  await expect(page.getByRole('region', { name: 'Custom currency' })).toHaveCount(1)
  await expect(page.getByRole('region', { name: 'Proxy' })).toHaveCount(0)

  await nav.getByRole('link', { name: 'Network' }).click()
  await expect(page.getByRole('region', { name: 'Proxy' })).toHaveCount(1)
  await nav.getByRole('link', { name: 'Data' }).click()
  await expect(page.getByRole('region', { name: 'History retention' })).toHaveCount(1)

  await page.setViewportSize({ width: 1500, height: 800 })
  await expect(page.getByRole('region', { name: 'History retention' })).toBeVisible()
})

test('desktop port controls stay hidden outside the Tauri shell', async ({ page }) => {
  await page.goto('/admin/settings')
  await expect(page.getByRole('heading', { name: 'Desktop', exact: true })).toHaveCount(0)

  await page.goto('/')
  await expect(page.getByRole('heading', { name: 'Fixed desktop port unavailable' })).toHaveCount(0)
})

test('sign out leaves no workspace visible, including on history navigation', async ({ page }) => {
  let authenticated = true
  await page.route('**/api/v1/auth/state', (route) =>
    route.fulfill({
      json: { mode: 'server', authenticated, setup_authorized: false, username: authenticated ? 'test-admin' : null },
    }),
  )
  await page.route('**/api/v1/auth/logout', (route) => {
    authenticated = false
    return route.fulfill({ status: 204 })
  })
  await page.route('**/api/v1/auth/refresh', (route) => route.fulfill({ status: 401 }))
  await page.goto('/admin/settings')
  await page.getByRole('button', { name: 'Personal menu' }).press('Enter')
  await page.getByRole('menuitem', { name: 'Personal settings' }).press('Enter')
  await expect(page.getByRole('main').getByText('test-admin', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Personal menu' }).press('Enter')
  await page.getByRole('menuitem', { name: 'Sign out' }).press('Enter')
  await page.waitForURL('**/login')
  await expect(page.getByRole('button', { name: 'Sign in', exact: true })).toBeVisible()
  await page.goBack()
  await expect(page).toHaveURL(/\/login$/)
  await expect(page.getByRole('button', { name: 'Sign in', exact: true })).toBeVisible()
  await expect(page.getByText('test-admin', { exact: true })).toHaveCount(0)
  await expect(page.getByRole('navigation', { name: 'Primary navigation' })).toHaveCount(0)
})

test('system theme follows browser color-scheme changes', async ({ page }) => {
  await page.emulateMedia({ colorScheme: 'light' })
  await page.goto('/account')
  const root = page.locator('html')
  const body = page.locator('body')
  await expect(root).not.toHaveClass(/\bdark\b/)
  const lightBackground = await body.evaluate((element) => getComputedStyle(element).backgroundColor)
  const themeGroup = page.locator('#theme-preference')
  await themeGroup.getByRole('radio', { name: 'System', exact: true }).click()

  await page.emulateMedia({ colorScheme: 'dark' })
  await expect(root).toHaveClass(/\bdark\b/)
  await expect(body).not.toHaveCSS('background-color', lightBackground)

  await themeGroup.getByRole('radio', { name: 'Light', exact: true }).click()
  await expect(root).not.toHaveClass(/\bdark\b/)
  await expect(body).toHaveCSS('background-color', lightBackground)
  await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-theme'))).toBe('light')
})

test('settings sections only scroll the main content', async ({ page }) => {
  await page.setViewportSize({ width: 900, height: 360 })
  await page.goto('/admin/settings?view=data')

  const trigger = page.getByRole('button', { name: 'Collapse navigation' })
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const initialTrigger = await trigger.boundingBox()
  const initialNavigation = await navigation.boundingBox()
  const lastSection = page.getByRole('region', { name: 'Files and uploads' })
  await lastSection.scrollIntoViewIfNeeded()
  await expect(lastSection).toBeVisible()
  await expect.poll(() => page.getByRole('main').evaluate((element) => element.scrollTop)).toBeGreaterThan(0)
  await expect.poll(() => page.evaluate(() => window.scrollY)).toBe(0)
  await expect.poll(async () => (await trigger.boundingBox())?.y).toBe(initialTrigger?.y)
  await expect.poll(async () => (await navigation.boundingBox())?.y).toBe(initialNavigation?.y)
  await trigger.click()
  await expect(page.getByRole('button', { name: 'Expand navigation' })).toBeVisible()
})

const standardPages = [
  '/allowances',
  '/api-keys',
  '/projects/default/connect',
  '/logs',
  '/media-generation',
  '/media-understanding',
  '/web-search',
  '/models',
  '/providers',
  '/settings',
  '/stats',
  '/vendor-plugins',
]

for (const path of standardPages) {
  test(`page header on ${path} is one title row without eyebrow or description`, async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.route('**/api/v1/media-understanding', (route) =>
      route.fulfill({
        json: {
          data: {
            image: { enabled: false, state: 'disabled', eligible_models: [] },
            audio: { enabled: false, state: 'disabled', eligible_models: [] },
          },
        },
      }),
    )
    await page.route('**/api/v1/reversible-redaction/rules', (route) =>
      route.fulfill({ json: { data: { rules: [], prefilter: '', filter: '' } } }),
    )
    await page.route('**/api/v1/reversible-redaction/discoveries**', (route) =>
      route.fulfill({ json: { data: { items: [], next_cursor: null } } }),
    )
    await page.goto(path)
    const title = page.getByRole('heading', { level: 1 })
    await expect(title).toHaveCount(1)
    const header = page.locator('header').filter({ has: title })
    await expect(header.locator('p')).toHaveCount(0)
    const box = (await header.boundingBox())!
    expect(box.height).toBeLessThan(48)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}

test('Credential Protection keeps the enable switch beside the heading', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.route('**/api/v1/reversible-redaction/rules', (route) =>
    route.fulfill({ json: { data: { rules: [], prefilter: '', filter: '' } } }),
  )
  await page.route('**/api/v1/reversible-redaction/discoveries**', (route) =>
    route.fulfill({ json: { data: { items: [], next_cursor: null } } }),
  )
  await page.goto('/admin/reversible-redaction')
  const title = page.getByRole('heading', { level: 1, name: 'Credential Protection' })
  await expect(title).toBeVisible()
  const header = page.locator('header').filter({ has: title })
  await expect(header.locator('p')).toHaveCount(0)
  // 总开关与标题同行，不再另占一个设置行。
  const toggle = header.getByRole('switch', { name: 'Enable credential protection' })
  await expect(toggle).toBeVisible()
  const [titleBox, toggleBox] = await Promise.all([title.boundingBox(), toggle.boundingBox()])
  expect(Math.abs(toggleBox!.y + toggleBox!.height / 2 - (titleBox!.y + titleBox!.height / 2))).toBeLessThan(
    titleBox!.height / 2,
  )
  expect(toggleBox!.x).toBeGreaterThanOrEqual(titleBox!.x + titleBox!.width)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

test('Conversation history keeps only the one-sentence local history risk under its title', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/projects/default/chat?view=history')
  const title = page.getByRole('heading', { level: 1, name: 'All conversations' })
  await expect(title).toBeVisible()
  const note = page.locator('header').filter({ has: title }).locator('p')
  await expect(note).toHaveCount(1)
  await expect(note).toHaveText('History stays in this browser; clearing site data deletes it.')
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  await expect(navigation.getByRole('link', { name: 'Legacy conversations' })).toHaveCount(0)
})

test('page header status sits on the title row and stays after the title on narrow screens', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin/logs')
  const title = page.getByRole('heading', { level: 1 })
  const header = page.locator('header').filter({ has: title })
  const status = header.getByRole('status')
  await expect(status).toBeVisible()
  const wideTitle = (await title.boundingBox())!
  const wideStatus = (await status.boundingBox())!
  expect(wideStatus.x).toBeGreaterThanOrEqual(wideTitle.x + wideTitle.width)
  expect(Math.abs(wideStatus.y + wideStatus.height / 2 - (wideTitle.y + wideTitle.height / 2))).toBeLessThan(
    wideTitle.height / 2,
  )

  await page.setViewportSize({ width: 320, height: 800 })
  const narrowTitle = (await title.boundingBox())!
  const narrowStatus = (await status.boundingBox())!
  expect(
    narrowStatus.x >= narrowTitle.x + narrowTitle.width || narrowStatus.y >= narrowTitle.y + narrowTitle.height - 1,
  ).toBe(true)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

test('shell insets stay symmetric when the mobile top bar replaces the desktop rail', async ({ page }) => {
  await page.goto('/projects/default/connect')
  const main = page.getByRole('main')
  await expect(main.getByRole('heading', { level: 1 })).toBeVisible()
  for (const width of [320, 767, 768, 1440]) {
    await page.setViewportSize({ width, height: 720 })
    await expect
      .poll(() =>
        // 断点切换可能重建滚动视口；在同一帧内查找并测量，避免跨帧持有已脱离的节点。
        page.evaluate(() => {
          const node = document.querySelector<HTMLElement>('[role="main"]')
          if (!node?.parentElement || !node.firstElementChild) return null
          const outer = node.getBoundingClientRect()
          const inner = node.firstElementChild.getBoundingClientRect()
          const top = inner.top - outer.top + node.scrollTop
          return {
            top: outer.top,
            frame: [innerWidth - outer.right, innerHeight - outer.bottom],
            rounded: parseFloat(getComputedStyle(node.parentElement).borderRadius) > 0,
            insets: [
              inner.left - outer.left,
              outer.right - inner.right,
              top,
              Math.round(node.scrollHeight - top - inner.height),
            ],
          }
        }),
      )
      .toEqual({
        top: width < 768 ? mobileTitlebarHeight : 40,
        frame: width < 768 ? [0, 0] : [8, 8],
        rounded: width >= 768,
        insets: [16, 16, 16, 16],
      })
  }
  const panel = main.locator('..')
  const initial = await panel.evaluate((node) => getComputedStyle(node).borderRadius)
  await page.addStyleTag({ content: ':root { --radius: 1.5rem; }' })
  await expect(panel).not.toHaveCSS('border-radius', initial)
})

test('workspace shadow extends past the sidebar and titlebar at both left corners', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.emulateMedia({ reducedMotion: 'reduce' })
  await page.goto('/projects/default/connect')
  const main = page.getByRole('main')
  await expect(page.getByRole('button', { name: 'Collapse navigation' })).toBeVisible()
  const frame = (await main.boundingBox())!
  // 柔和阴影在圆角对角线最远端不可见。沿 12px 圆角的两条切边分别检查顶/底栏和侧栏，采样点均在面板外。
  const strip = await page.screenshot({
    clip: { x: frame.x - 8, y: frame.y - 1, width: 20, height: frame.height + 2 },
    scale: 'css',
  })
  const shaded = await page.evaluate(async (png) => {
    const image = new Image()
    image.src = `data:image/png;base64,${png}`
    await image.decode()
    const canvas = document.createElement('canvas')
    canvas.width = image.width
    canvas.height = image.height
    const ctx = canvas.getContext('2d')!
    ctx.drawImage(image, 0, 0)
    const shadedRow = (y: number, width: number) => {
      const row = ctx.getImageData(0, y, width, 1).data
      return row[row.length - 3] < row[1]
    }
    return {
      horizontal: [shadedRow(0, image.width), shadedRow(image.height - 1, image.width)],
      sidebar: [shadedRow(12, 8), shadedRow(image.height - 13, 8)],
    }
  }, strip.toString('base64'))
  expect(shaded).toEqual({ horizontal: [true, true], sidebar: [true, true] })
})

test('a long settings column keeps its bottom inset after scrolling to the end', async ({ page }) => {
  await page.setViewportSize({ width: 1250, height: 540 })
  await page.goto('/admin/settings')
  await expect(page.locator('#currency')).toBeVisible()
  const main = page.getByRole('main')
  await expect
    .poll(() =>
      main.evaluate((node) => {
        node.scrollTop = node.scrollHeight
        const content = node.querySelector('.settings-column')!
        return node.scrollTop > 0
          ? Math.round(node.getBoundingClientRect().bottom - content.getBoundingClientRect().bottom)
          : null
      }),
    )
    .toBe(16)
})

test('content container centers full workspaces, resource lists and forms within the shell', async ({ page }) => {
  const container = page.getByRole('main').locator('> div')
  const containerBox = async () => {
    const box = await container.boundingBox()
    return box && { x: Math.round(box.x), width: Math.round(box.width) }
  }

  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin/providers')
  await expect(container.getByRole('heading', { level: 1 })).toBeVisible()
  const gutter = 8
  await expect.poll(containerBox).toEqual({ x: 256 + 16, width: 1440 - 256 - gutter - 2 * 16 })

  await page.setViewportSize({ width: 2560, height: 1440 })
  const workspace = { x: 256 + (2560 - 256 - gutter - 1920) / 2, width: 1920 }
  await expect.poll(containerBox).toEqual(workspace)
  await page.getByRole('button', { name: 'Collapse navigation' }).click()
  await expect.poll(containerBox).toEqual({ x: 48 + (2560 - 48 - gutter - 1920) / 2, width: 1920 })

  await page.getByRole('button', { name: 'Expand navigation' }).click()
  await expect.poll(containerBox).toEqual(workspace)
  const titleOf = async (path: string) => {
    await page.goto(path)
    // 刷新后先出现启动页（自带 main 与 h1），页头必须限定在应用壳层容器内，否则会量到随后被卸载的启动标题。
    const title = container.getByRole('heading', { level: 1 })
    await expect(title).toBeVisible()
    // 标题在数据载入后可能被替换，轮询到稳定的盒子再取位置。
    await expect.poll(async () => (await title.boundingBox()) !== null).toBe(true)
    return Math.round((await title.boundingBox())!.x)
  }
  expect(await titleOf('/providers/missing-provider')).toBe(workspace.x)
  expect(await titleOf('/providers')).toBeGreaterThan(workspace.x)

  // 双栏编辑器整体居中；标题和保存栏对齐表单左缘。
  const formTitleLeft = await titleOf('/models/new')
  const form = (await container.locator('form').first().boundingBox())!
  const actions = (await container.locator('[data-slot="model-editor-footer"]').boundingBox())!
  expect(form.x).toBeGreaterThan(workspace.x)
  expect(Math.abs(formTitleLeft - form.x)).toBeLessThanOrEqual(1)
  expect(Math.abs(actions.x - form.x)).toBeLessThanOrEqual(1)
  expect(Math.abs(form.x - workspace.x - (workspace.width - form.width) / 2)).toBeLessThanOrEqual(1)
  await expect.poll(containerBox).toMatchObject({ x: workspace.x, width: 1920 })
})
