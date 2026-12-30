import { expect, test, type Page } from '@playwright/test'

import { prepareApp, projectCapabilitiesFixture } from './prepare-app'

test.use({ timezoneId: 'Asia/Shanghai' })

async function prepareLocalePage(page: Page, languages: string[], savedLocale?: string): Promise<void> {
  await page.addInitScript(
    ({ clientLanguages, locale }) => {
      Object.defineProperty(navigator, 'languages', { configurable: true, value: clientLanguages })
      Object.defineProperty(navigator, 'language', { configurable: true, value: clientLanguages[0] ?? '' })

      if (locale !== undefined) localStorage.setItem('stravia-locale', locale)
    },
    { clientLanguages: languages, locale: savedLocale },
  )

  await prepareApp(page, { seedBrowser: false })
}

test('document declares the saved UI language before application modules load and opts out of translation', async ({
  page,
}) => {
  await prepareLocalePage(page, ['en-US'], 'zh-CN')
  await page.route('**/_app/**/*.js', (route) => route.abort())
  await page.goto('/login', { waitUntil: 'domcontentloaded' })
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN')
  await expect(page).toHaveTitle('Stravia')
  await expect(page.locator('html')).toHaveAttribute('translate', 'no')
})

for (const clientLocale of ['zh-CN', 'zh-SG', 'zh-Hans']) {
  test(`first visit selects and persists Simplified Chinese for ${clientLocale}`, async ({ page }) => {
    await prepareLocalePage(page, [clientLocale, 'en-US'])
    await page.goto('/projects/default/chat')

    await expect(page.getByRole('heading', { name: '新对话', exact: true })).toBeVisible()
    await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN')
    await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-locale'))).toBe('zh-CN')
  })
}

for (const clientLocale of ['zh-TW', 'zh-HK', 'zh-Hant']) {
  test(`first visit keeps English for unsupported Traditional Chinese ${clientLocale}`, async ({ page }) => {
    await prepareLocalePage(page, [clientLocale])
    await page.goto('/projects/default/chat')

    await expect(page.getByRole('heading', { name: 'New conversation', exact: true })).toBeVisible()
    await expect(page.locator('html')).toHaveAttribute('lang', 'en-US')
    await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-locale'))).toBe('en-US')
  })
}

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`brand has a localized accessible name in the shell, CLI authorization and login (${locale})`, async ({
    page,
  }) => {
    await prepareLocalePage(page, [locale], locale)
    const name = locale === 'en-US' ? 'Stravia' : 'Stravia 观策行'
    const authBrand = page.locator('main.auth-page').getByRole('img')
    const shellBrand = page.locator('.shell-brand')
    await page.goto('/admin')
    await expect(shellBrand).toBeVisible()
    await expect(shellBrand).toHaveRole('img')
    await expect(shellBrand).toHaveAccessibleName(name)
    await expect(shellBrand.getByRole('img')).toHaveCount(0)
    await page.goto('/cli/authorize?device')
    await expect(authBrand).toBeVisible()
    await expect(authBrand).toHaveAccessibleName(name)
    await page.route('**/api/v1/auth/state', (route) =>
      route.fulfill({ json: { mode: 'server', authenticated: false, setup_authorized: false, username: null } }),
    )
    await page.goto('/login')
    await expect(authBrand).toBeVisible()
    await expect(authBrand).toHaveAccessibleName(name)
  })
}

test('global overview title follows language and navigation', async ({ page }) => {
  await prepareLocalePage(page, ['en-US'])
  await page.goto('/admin')
  await expect(page).toHaveTitle('Global overview · Stravia')
  await page.getByRole('button', { name: 'Personal menu' }).click()
  await page.getByRole('menuitem', { name: 'Personal settings' }).click()
  await expect(page).toHaveTitle('Personal settings · Stravia')
  await page.getByRole('radio', { name: '简体中文', exact: true }).click()
  await expect(page).toHaveTitle('个人设置 · Stravia')
  await page.goBack()
  await expect(page).toHaveTitle('全局概览 · Stravia')
})

test('saved language takes precedence over the client locale', async ({ page }) => {
  await prepareLocalePage(page, ['zh-CN'], 'en-US')
  await page.goto('/projects/default/chat')

  await expect(page.getByRole('heading', { name: 'New conversation', exact: true })).toBeVisible()
  await expect(page.locator('html')).toHaveAttribute('lang', 'en-US')
  await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-locale'))).toBe('en-US')
})

test('CLI authorization titles include the brand once for both request types', async ({ page }) => {
  await prepareLocalePage(page, ['en-US'])
  await page.goto('/cli/authorize?device')
  await expect(page).toHaveTitle('Authorize Stravia CLI (experimental)')
  await page.goto('/cli/authorize?approval=example')
  await expect(page).toHaveTitle('Review a CLI request · Stravia')
})

test('Login switches language without navigation or losing form state', async ({ page }) => {
  await prepareLocalePage(page, ['en-US'])
  await page.route('**/api/v1/auth/state', async (route) => {
    await route.fulfill({ json: { mode: 'server', authenticated: false, setup_authorized: false, username: null } })
  })
  await page.route('**/api/v1/auth/login', async (route) => {
    await route.fulfill({ status: 401, json: { error: 'unauthorized' } })
  })
  await page.goto('/login')
  await expect(page).toHaveTitle('Sign in to Stravia')
  await page.getByLabel('Username').fill('draft-admin')
  await page.getByLabel('Password', { exact: true }).fill('draft-password')
  await page.getByRole('button', { name: 'Sign in', exact: true }).click()
  await expect(page.getByText('The username or password is incorrect.', { exact: true })).toBeVisible()

  let navigationCount = 0
  page.on('framenavigated', (frame) => {
    if (frame === page.mainFrame()) navigationCount += 1
  })
  await page.getByRole('combobox', { name: 'Language', exact: true }).click()
  await page.getByRole('option', { name: '简体中文' }).click()

  await expect(page).toHaveTitle('登录 Stravia')
  await expect(page.getByRole('heading', { name: '登录 Stravia' })).toBeVisible()
  await expect(page.getByText('用户名或密码错误。', { exact: true })).toBeVisible()
  await expect(page.locator('[aria-label="语言"]')).toBeVisible()
  await expect(page.getByLabel('用户名')).toHaveValue('draft-admin')
  await expect(page.getByLabel('密码', { exact: true })).toHaveValue('draft-password')
  await expect(page.getByRole('button', { name: '显示密码' })).toBeVisible()
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN')
  await expect(page).toHaveURL(/\/login$/)
  expect(navigationCount).toBe(0)
})

test('keyboard access to personal preferences persists across reloads and projects', async ({ page }) => {
  await prepareApp(page)
  await page.route('**/api/v1/projects/{alpha,beta}', async (route) => {
    const id = new URL(route.request().url()).pathname.split('/').at(-1)
    await route.fulfill({
      json: {
        data: {
          id,
          name: id,
          description: '',
          is_default: false,
          is_enabled: true,
          rpm_limit: null,
          allow_all_models: true,
          model_ids: [],
          feature_overrides: {},
          api_key_count: 0,
          created_at: '2026-08-17T00:00:00Z',
          updated_at: '2026-08-17T00:00:00Z',
        },
      },
    })
  })
  await page.route('**/api/v1/currency', (route) => route.fulfill({ json: { data: { custom: null } } }))
  await page.route('**/api/v1/projects/*/capabilities', (route) => {
    const project_id = new URL(route.request().url()).pathname.split('/').at(-2)
    return route.fulfill({ json: { data: projectCapabilitiesFixture(project_id ?? '') } })
  })
  await page.goto('/projects/alpha')
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('alpha')
  await page.getByRole('button', { name: 'Collapse navigation' }).press('Enter')
  await page.getByRole('button', { name: 'Personal menu' }).press('Enter')
  await page.getByRole('menuitem', { name: 'Personal settings' }).press('Enter')
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Personal settings')
  await page.getByRole('radio', { name: 'Dark', exact: true }).click()
  await page.getByRole('radio', { name: '简体中文', exact: true }).click()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('个人设置')
  await page.reload()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('个人设置')
  await page.goto('/projects/beta')
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('beta')
  await page.getByRole('button', { name: '个人菜单' }).press('Enter')
  await expect(page.getByRole('menuitem', { name: '个人设置' })).toBeVisible()
  await expect(page.locator('html')).toHaveAttribute('lang', 'zh-CN')
  await expect(page.locator('html')).toHaveClass(/\bdark\b/)
})

test('localized Request Records keep one local timestamp across canvas and detail', async ({ page }) => {
  await prepareLocalePage(page, ['zh-CN'], 'zh-CN')
  const startedAt = Date.UTC(2026, 0, 2, 0, 4, 5)
  const interaction = {
    id: 'localized-interaction',
    root_id: 'localized-root',
    parent_interaction_id: null,
    generation_root_id: null,
    first_route_id: 'gpt-route',
    first_model_display_name: 'GPT 5.6',
    status: 'completed',
    started_at: startedAt,
    last_active_at: startedAt + 42,
    input: { refs: [{ content_id: 1, raw_len: 18 }], raw_len: 18 },
    output: { refs: [], raw_len: 0 },
    failed_request: true,
    client_output_delivered: true,
    usage: {
      input_tokens: null,
      output_tokens: 34,
      cache_read_tokens: null,
      cache_write_tokens: null,
      reasoning_tokens: null,
    },
    debug_status: 'none',
    observation_gap: false,
    matched: true,
    last_event_sequence: 4,
    context_events: [],
  }
  const root = { id: 'localized-root', last_active_at: startedAt + 42, interactions: [interaction] }
  await page.route('**/api/v1/observations/interactions?**', async (route) => {
    await route.fulfill({
      json: {
        data: {
          anchor_at: startedAt + 86_400_000,
          window_index: 0,
          window_start: startedAt,
          window_end: startedAt + 86_400_000,
          roots: [root],
          root_total: 1,
          next_cursor: null,
          snapshot_sequence: 4,
        },
      },
    })
  })
  await page.route('**/api/v1/observations/interactions/localized-interaction**', async (route) => {
    const summary = { interaction, root, snapshot_sequence: 4 }
    const path = new URL(route.request().url()).pathname
    const data = path.endsWith('/events')
      ? { runs: [], snapshot_sequence: 4, next_cursor: null }
      : path.endsWith('/summary')
        ? summary
        : { ...summary, input_text: '用户输入问题', output_text: '', runs: [], older_events_cursor: null }
    await route.fulfill({ json: { data } })
  })
  await page.route('**/api/v1/observations/contents?**', async (route) => {
    await route.fulfill({
      json: { data: { contents: [{ content_id: 1, format: 'text', raw_len: 18, body: '用户输入问题' }] } },
    })
  })
  await page.goto('/logs')

  const localTimestamp = '2026/1/2 08:04:05'
  await expect(page.getByText(localTimestamp, { exact: true })).toBeVisible()
  const interactionNode = page.getByRole('button', { name: 'GPT 5.6，已完成，先前请求失败', exact: true })
  await expect(interactionNode.getByText('先前请求失败', { exact: true })).toBeVisible()
  await expect(interactionNode.getByRole('button', { name: '模型输出', exact: true })).toContainText(
    '已交付输出，没有可显示的文本。',
  )
  await interactionNode.click()
  const inspector = page.getByRole('complementary', { name: '观测详情' })
  await expect(inspector).toBeVisible()
  await expect(inspector.getByRole('log', { name: '对话' }).locator('time').first()).toHaveText(localTimestamp)
  await expect(inspector.getByRole('button', { name: '关闭' })).toBeVisible()
})

test('known backend errors localize while unknown diagnostics remain visible', async ({ page }) => {
  await prepareLocalePage(page, ['zh-CN'], 'zh-CN')
  let error = JSON.stringify({ code: 'AUTH_SESSION_REPLACED', message: 'internal replacement diagnostic' })
  await page.route('**/api/v1/projects/default/models', async (route) => {
    await route.fulfill({ status: 400, json: { error } })
  })
  await page.goto('/projects/default/chat')

  await expect(page.getByText('此次 OAuth 登录已被新的登录取代，请继续完成最新的登录。')).toBeVisible()
  await expect(page.getByText('internal replacement diagnostic')).toHaveCount(0)

  error = 'upstream exploded'
  await page.getByRole('button', { name: '重试' }).click()
  await expect(page.getByText('请求失败')).toBeVisible()
  await expect(page.getByText('upstream exploded')).toHaveCount(0)
})
