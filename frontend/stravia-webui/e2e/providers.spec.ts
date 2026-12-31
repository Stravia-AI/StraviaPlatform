import { emptyStats } from './stats-fixtures'
import { expect, test, type Page } from '@playwright/test'

import type { ManagedProvider } from '../src/lib/generated/admin/types.gen'
import type { ProviderMetadata } from '../src/lib/types'
import { midConversationField } from '../test/provider-mid-conversation'
import { prepareApp, routePage } from './prepare-app'

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

for (const locale of ['en-US', 'zh-CN']) {
  test(`shows independent credential and allowance evidence in list and detail (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    const provider = {
      id: 'paused-provider',
      name: 'Paused account',
      vendor: 'openai',
      channel: 'default',
      protocol: 'openai-compatible',
      base_url: 'https://fixture.invalid/v1',
      proxy_mode: 'none',
      configured_credential_fields: ['api_key'],
      is_enabled: true,
      credential_status: 'invalid',
      created_at: '2026-01-01T00:00:00Z',
      updated_at: '2026-01-01T00:00:00Z',
      allowance_suspension: {
        suspended_at: '2026-09-01T12:00:00Z',
        triggered_keys: ['weekly'],
        earliest_reset_at: 1788883200000,
      },
    }
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
    await page.clock.setFixedTime(provider.allowance_suspension.earliest_reset_at - 65 * 60_000)
    const reset = locale === 'en-US' ? 'Expected to reset in 1h 5m' : '预计 1 小时 5 分钟后重置'
    await page.route('**/api/v1/providers/paused-provider', (route) => route.fulfill({ json: { data: provider } }))
    await page.route('**/api/v1/providers/paused-provider/models', (route) =>
      route.fulfill({ json: { data: { ...routePage([]) } } }),
    )
    await page.goto('/providers')
    await expect(
      page
        .getByRole('status')
        .filter({ hasText: locale === 'en-US' ? 'Credential invalid' : '凭据失效' })
        .first(),
    ).toBeVisible()
    const pauseLabel = locale === 'en-US' ? 'Allowance paused' : '额度暂停'
    const pause = page.getByRole('button', { name: pauseLabel, exact: true }).first()
    await expect(pause).toBeVisible()
    const row = page.getByRole('row').filter({ has: pause })
    const height = (await row.boundingBox())!.height
    expect(height).toBeLessThan(100)
    await pause.hover()
    await expect(page.getByRole('tooltip')).toContainText('weekly')
    await expect(page.getByRole('tooltip')).toContainText(reset)
    expect((await row.boundingBox())!.height).toBe(height)
    await pause.press('Escape')
    await expect(page.getByRole('tooltip')).not.toBeVisible()
    await pause.press('Tab')
    await pause.focus()
    await expect(page.getByRole('tooltip')).toContainText('weekly')
    await page.goto('/providers/paused-provider?view=connection')
    await expect(
      page
        .getByRole('status')
        .filter({ hasText: locale === 'en-US' ? 'Credential invalid' : '凭据失效' })
        .first(),
    ).toBeVisible()
    await expect(page.getByRole('button', { name: reset })).toBeVisible()
    await page.getByRole('button', { name: pauseLabel, exact: true }).focus()
    await expect(page.getByRole('tooltip')).toContainText('weekly')
    await page.setViewportSize({ width: 320, height: 850 })
    await page.goto('/providers')
    const mobilePause = page.getByRole('button', { name: pauseLabel, exact: true })
    await mobilePause.click()
    await expect(page).toHaveURL(/\/providers$/)
    const tooltip = page.getByRole('tooltip')
    await expect(tooltip).toContainText('weekly')
    const bounds = (await tooltip.boundingBox())!
    expect(bounds.x).toBeGreaterThanOrEqual(0)
    expect(bounds.x + bounds.width).toBeLessThanOrEqual(320)
    await mobilePause.press('Escape')
    await expect(tooltip).not.toBeVisible()
    await mobilePause.click()
    await expect(tooltip).toContainText('weekly')
  })
}

test('Provider detail header names the provider, keeps status on the title row, and keeps recovery when missing', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  const provider = {
    id: 'unnamed-provider',
    name: '',
    vendor: 'openai',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://fixture.invalid/v1',
    proxy_mode: 'none',
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    credential_status: 'invalid',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  await page.route('**/api/v1/providers/unnamed-provider/models', (route) =>
    route.fulfill({ json: { data: { ...routePage([]) } } }),
  )

  await page.goto('/providers/unnamed-provider?view=connection')
  const title = page.getByRole('heading', { level: 1 })
  await expect(title).toHaveText('unnamed-provider')
  const header = page.locator('header').filter({ has: title })
  await expect(header.locator('p')).toHaveCount(0)
  const status = header.getByRole('status').filter({ hasText: 'Credential invalid' })
  await expect(status).toBeVisible()
  const titleBox = (await title.boundingBox())!
  const statusBox = (await status.boundingBox())!
  expect(statusBox.x).toBeGreaterThanOrEqual(titleBox.x + titleBox.width)
  expect(Math.abs(statusBox.y + statusBox.height / 2 - (titleBox.y + titleBox.height / 2))).toBeLessThan(
    titleBox.height / 2,
  )

  await page.goto('/providers/missing-provider')
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Provider not found')
  await expect(page.getByRole('main').getByText('This saved provider is no longer available.')).toHaveCount(0)
  await expect(page.getByRole('link', { name: 'Back to providers' })).toHaveAttribute('href', '/admin/providers')
})

interface CheckRequestBody {
  configuration?: {
    provider_id?: string
    vendor_id?: string
    channel?: string
    base_url?: string
    options?: Record<string, unknown>
    credentials?: Record<string, unknown>
  }
  proxy_mode?: string
  authorization_id?: string
}

test('Provider detail checks the current draft, separates stages, and never saves it', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  const provider = {
    id: 'check-provider',
    name: 'Check Provider',
    vendor: 'openai',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://fixture.invalid/v1',
    proxy_mode: 'none',
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  await page.route('**/api/v1/providers/check-provider/models', (route) =>
    route.fulfill({ json: { data: { ...routePage([]) } } }),
  )

  const requests: Array<{ method: string; body: CheckRequestBody }> = []
  const saves: string[] = []
  page.on('request', (request) => {
    if (request.method() === 'PATCH' && new URL(request.url()).pathname === '/api/v1/providers/check-provider') {
      saves.push(request.url())
    }
  })

  let mode: 'configuration' | 'upstream' | 'unsupported' | 'passed' = 'configuration'
  let gateForStale = false
  const release = Promise.withResolvers<void>()
  const staleRelease = Promise.withResolvers<void>()
  await page.route('**/api/v1/providers/check-provider/test', async (route) => {
    requests.push({ method: route.request().method(), body: route.request().postDataJSON() })
    if (mode === 'configuration') {
      await (gateForStale ? staleRelease.promise : release.promise)
      await route.fulfill({
        json: {
          data: {
            status: 'failed',
            stage: 'configuration',
            code: 'invalid_configuration',
            field: 'base_url',
            issues: [
              {
                field: 'base_url',
                code: 'invalid_value',
                message: { 'en-US': 'Enter a valid Base URL.', 'zh-CN': '请输入有效的 Base URL。' },
              },
              {
                field: 'api_key',
                code: 'required',
                message: { 'en-US': 'API key is required.', 'zh-CN': 'API 密钥为必填项。' },
              },
            ],
          },
        },
      })
      return
    }
    if (mode === 'upstream') {
      await route.fulfill({
        json: {
          data: {
            status: 'failed',
            stage: 'upstream',
            code: 'authentication_failed',
            upstream_status: 401,
            issues: [],
          },
        },
      })
      return
    }
    if (mode === 'unsupported') {
      await route.fulfill({ json: { data: { status: 'unsupported', code: 'connection_check_unsupported' } } })
      return
    }
    await route.fulfill({ json: { data: { status: 'passed', verified: 'endpoint_and_credentials', duration_ms: 12 } } })
  })

  await page.goto('/providers/check-provider?view=connection')
  const testButton = page.locator('[data-provider-connection-check]')
  await expect(testButton).toBeVisible()
  await expect(testButton).toHaveText('Test connection')
  await expect(testButton).toHaveAttribute('aria-busy', 'false')

  await testButton.click()
  await expect(testButton).toHaveAttribute('aria-busy', 'true')
  await expect(testButton).toContainText('Testing…')
  await expect(testButton.getByText('Test connection', { exact: true })).toBeHidden()
  release.resolve()
  const configurationAlert = page.getByRole('alert').filter({ hasText: 'Configuration check failed' })
  await expect(configurationAlert).toBeVisible()
  await expect(page.locator('#provider-base-url')).toHaveAttribute('aria-invalid', 'true')
  await expect(page.getByText('Enter a valid Base URL.', { exact: true })).toBeVisible()
  await expect(page.getByText('API key is required.', { exact: true })).toBeVisible()
  await expect(page.locator('#provider-base-url')).toHaveValue('https://fixture.invalid/v1')
  expect(requests[0].method).toBe('POST')
  expect(requests[0].body).toMatchObject({
    configuration: {
      provider_id: 'check-provider',
      vendor_id: 'openai',
      channel: 'default',
      base_url: 'https://fixture.invalid/v1',
      options: {},
      credentials: {},
    },
    proxy_mode: 'none',
  })
  expect(requests[0].body).not.toHaveProperty('authorization_id')

  await page.locator('#provider-base-url').fill('https://changed.invalid/v1')
  await expect(configurationAlert).toHaveCount(0)
  await expect(page.getByText('Enter a valid Base URL.', { exact: true })).toHaveCount(0)

  mode = 'upstream'
  await testButton.click()
  await expect(page.getByRole('alert').filter({ hasText: 'Upstream' })).toContainText('401')
  expect(requests[1].body.configuration?.base_url).toBe('https://changed.invalid/v1')

  mode = 'unsupported'
  await testButton.click()
  await expect(testButton).toHaveAttribute('aria-busy', 'false')
  await expect(page.getByRole('alert').filter({ hasText: 'check failed' })).toHaveCount(0)

  mode = 'passed'
  await testButton.click()
  await expect(testButton).toHaveAttribute('aria-busy', 'false')
  expect(requests).toHaveLength(4)

  // 检查进行中修改草稿：旧结果即使随后返回也不得写回当前界面。
  mode = 'configuration'
  gateForStale = true
  await testButton.click()
  await expect(testButton).toHaveAttribute('aria-busy', 'true')
  await expect.poll(() => requests.length).toBe(5)
  const cancelled = page.waitForEvent('requestfailed', (request) =>
    request.url().endsWith('/api/v1/providers/check-provider/test'),
  )
  await page.locator('#provider-base-url').fill('https://later.invalid/v1')
  await expect(testButton).toHaveAttribute('aria-busy', 'false')
  staleRelease.resolve()
  expect((await cancelled).failure()?.errorText).toContain('ABORTED')
  await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => resolve())))
  await expect(configurationAlert).toHaveCount(0)
  expect(requests).toHaveLength(5)
  expect(requests[4].body.configuration?.base_url).toBe('https://changed.invalid/v1')
  await expect(page.locator('#provider-base-url')).toHaveValue('https://later.invalid/v1')
  expect(saves).toHaveLength(0)
})

test('service cards filter sign-in methods and use host logos before letter fallback', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  const pluginSvg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><circle cx=".5" cy=".5" r=".5"/></svg>'
  const descriptors = [
    {
      provider_id: 'openai',
      plugin: { id: 'base', name: 'Stravia Base Providers' },
      catalog_id: 'openai',
      display_name: 'OpenAI',
      description: 'OpenAI API connections.',
      channels: [
        {
          id: 'default',
          name: { 'en-US': 'OpenAI API', 'zh-CN': 'OpenAI API' },
          description: { 'en-US': 'API key', 'zh-CN': 'API 密钥' },
          auth: null,
          protocol: 'openai-compatible',
          default_base_url: 'https://api.openai.com/v1',
          capabilities: ['infer'],
          model_capabilities: [],
        },
      ],
      capabilities: ['infer'],
      config_fields: [],
      config_groups: [],
      network: { base_url_field: null, extra_origins: [], field_origins: [] },
      data_compat: {
        config_fields_format: 1,
        private_state_format: 1,
        credentials_format: 1,
        model_metadata_format: 1,
      },
    },
    {
      provider_id: 'openai-codex',
      plugin: { id: 'openai-codex', name: 'OpenAI Codex' },
      catalog_id: 'openai',
      icon_svg: pluginSvg,
      display_name: 'OpenAI Codex',
      description: 'Codex OAuth account connections.',
      channels: [
        {
          id: 'codex',
          name: { 'en-US': 'Codex', 'zh-CN': 'Codex' },
          description: { 'en-US': 'OAuth account', 'zh-CN': 'OAuth 账号' },
          auth: { flow: 'authorization_code' },
          protocol: 'open-responses',
          default_base_url: 'https://chatgpt.com/backend-api/codex',
          capabilities: ['infer', 'auth_oauth'],
          model_capabilities: [],
        },
      ],
      capabilities: ['infer', 'auth_oauth'],
      config_fields: [],
      config_groups: [],
      network: { base_url_field: null, extra_origins: [], field_origins: [] },
      data_compat: {
        config_fields_format: 1,
        private_state_format: 1,
        credentials_format: 1,
        model_metadata_format: 1,
      },
    },
  ] satisfies ProviderMetadata[]
  await page.route('**/api/v1/vendors*', (route) => route.fulfill({ json: { data: routePage(descriptors) } }))
  let failLogo = false
  const logoRequests: string[] = []
  await page.route('**/api/v1/catalog/providers/*/logo', async (route) => {
    logoRequests.push(new URL(route.request().url()).pathname.split('/').at(-2) ?? '')
    if (failLogo) {
      await route.fulfill({ status: 404, body: '' })
    } else {
      await route.fulfill({
        contentType: 'image/svg+xml',
        body: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><path d="M0 0h1v1H0z"/></svg>',
      })
    }
  })
  await page.goto('/providers')
  await page.getByRole('button', { name: /添加.*供应商/ }).click()
  const grid = page.locator('[data-provider-grid]')
  const openAi = grid.getByRole('button', { name: /^OpenAI API 密钥$/ })
  const codex = grid.getByRole('button', { name: /Codex · OAuth 账号/ })
  await expect(openAi.locator('img')).toHaveAttribute('src', /\/catalog\/providers\/openai\/logo$/)
  await expect
    .poll(() => openAi.locator('img').evaluate((img: HTMLImageElement) => img.naturalWidth))
    .toBeGreaterThan(0)
  await expect(codex.locator('img')).toHaveAttribute('src', /^data:image\/svg\+xml,/)
  await expect.poll(() => codex.locator('img').evaluate((img: HTMLImageElement) => img.naturalWidth)).toBeGreaterThan(0)
  // 专属插件的 icon_svg 直接渲染，不再请求同一个目录 logo。
  await expect.poll(() => logoRequests.toSorted()).toEqual(['openai'])

  const search = page.locator('[data-provider-toolbar] input')
  // 内置 base 的卡片不重复标注来源；外部插件的入口保留来源名称与 ID。
  await expect(openAi).not.toContainText('Stravia Base Providers')
  await expect(codex).toContainText('插件：OpenAI Codex（openai-codex）')
  await search.fill('账号')
  await expect(grid.getByRole('button')).toHaveCount(1)
  await expect(codex).toBeVisible()
  await search.fill('API 密钥')
  await expect(openAi).toBeVisible()
  await expect(grid.getByRole('button', { name: /OAuth 账号/ })).toHaveCount(0)

  failLogo = true
  logoRequests.length = 0
  await page.reload()
  await page.getByRole('button', { name: /添加.*供应商/ }).click()
  await expect.poll(() => logoRequests.toSorted()).toEqual(['openai'])
  await expect(openAi.locator('img')).toHaveCount(0)
  await expect(openAi.locator('.route-provider-mark')).toHaveText('O')
  await expect(openAi.locator('.route-provider-mark')).toBeVisible()
  await expect(codex.locator('img')).toHaveAttribute('src', /^data:image\/svg\+xml,/)
  await expect.poll(() => codex.locator('img').evaluate((img: HTMLImageElement) => img.naturalWidth)).toBeGreaterThan(0)
})

test('model ID suggestions preserve arbitrary text, composition, and form focus', async ({ page }) => {
  await page.goto('/models/new')
  const modelId = page.locator('#route-model-id')
  const displayName = page.locator('#route-display-name')
  await displayName.fill('Unsaved display name')
  await modelId.fill('private/自定义-model')
  await modelId.press('Enter')
  await expect(modelId).toHaveValue('private/自定义-model')
  await expect(displayName).toHaveValue('Unsaved display name')
  await expect(page).toHaveURL(/\/models\/new$/)

  await modelId.fill('gpt-5.4')
  await expect(page.getByRole('option', { name: /GPT-5.4/ })).toBeVisible()
  await modelId.dispatchEvent('compositionstart')
  await modelId.dispatchEvent('keydown', { key: 'Enter', code: 'Enter', isComposing: true, bubbles: true })
  await expect(modelId).toHaveValue('gpt-5.4')
  await expect(displayName).toHaveValue('Unsaved display name')
  await expect(page.getByRole('option', { name: /GPT-5.4/ })).toBeVisible()
  await modelId.dispatchEvent('compositionend')
  await modelId.press('ArrowDown')
  await modelId.press('Enter')
  await expect(modelId).toHaveValue('gpt-5.4')
  await expect(displayName).toHaveValue('GPT-5.4')
  await expect(modelId).toBeFocused()

  await modelId.fill('claude')
  await modelId.press('Escape')
  await expect(page.getByRole('option', { name: /Claude Opus/ })).not.toBeVisible()
  await expect(modelId).toHaveValue('claude')
  await modelId.press('Tab')
  await expect(page.getByRole('button', { name: 'Clear selected model', exact: true })).toBeFocused()
  await page.keyboard.press('Tab')
  await expect(displayName).toBeFocused()
  await modelId.click()
  await expect(page.getByRole('option', { name: /Claude Opus/ })).toBeVisible()
  await page.getByRole('button', { name: 'Clear selected model', exact: true }).click()
  await expect(modelId).toHaveValue('')
  await expect(displayName).toHaveValue('')
  await expect(modelId).toBeFocused()
})

for (const width of [1440, 320]) {
  test(`model ID suggestions keep long variant names and IDs readable at ${width}px`, async ({ page }) => {
    const models = [
      { id: 'deepseek/deepseek-v4-flash', name: 'DeepSeek V4 Flash' },
      { id: 'deepseek/deepseek-v4-flash-thinking', name: 'DeepSeek V4 Flash Thinking' },
      { id: 'deepseek/deepseek-v4-flash-thinking-preview-20261020', name: 'DeepSeek V4 Flash Thinking Preview' },
    ]
    await page.route('**/api/v1/catalog/models', (route) =>
      route.fulfill({
        json: { data: { revision: 'long-names', generated_at: '2026-08-20T14:01:40Z', ...routePage(models) } },
      }),
    )
    await page.setViewportSize({ width, height: 900 })
    await page.goto('/models/new')
    await page.locator('#route-model-id').fill('deepseek-v4')
    const options = page.getByRole('option')
    await expect(options).toHaveCount(models.length)
    const clipped = await options.evaluateAll((items) =>
      items.flatMap((item) =>
        Array.from(item.querySelectorAll('span'))
          .filter((span) => span.scrollWidth > span.clientWidth + 1)
          .map((span) => span.textContent),
      ),
    )
    expect(clipped).toEqual([])
    const field = page.locator('[data-slot="input-group"]').filter({ has: page.locator('#route-model-id') })
    const popover = page
      .locator('[data-slot="popover-content"]')
      .filter({ has: page.locator('#route-model-id-options') })
    // 下拉与整个输入框（含清除按钮）左右对齐；轮询以等待打开时的缩放动画结束。
    await expect
      .poll(async () => {
        const [fieldBox, popoverBox] = await Promise.all([field.boundingBox(), popover.boundingBox()])
        return (
          Math.abs(popoverBox!.x - fieldBox!.x) <= 1 &&
          Math.abs(popoverBox!.x + popoverBox!.width - (fieldBox!.x + fieldBox!.width)) <= 1
        )
      })
      .toBe(true)
  })
}

test('configured Providers table shows available inventory, upstream activity and cost, and persists column customization', async ({
  page,
}) => {
  const timestamp = '2026-01-01T00:00:00Z'
  const configuredProviders = [
    {
      id: 'zeta-provider',
      name: 'Zeta Service',
      vendor: 'openai',
      protocol: 'openai-compatible',
      base_url: 'https://zeta.example/v1',
      proxy_mode: 'none',
      channel: 'default',
      configured_credential_fields: ['api_key'],
      is_enabled: true,
      model_inventory: {
        total: 3,
        available: 1,
        route_purposes: ['inference'],
        in_progress: false,
        last_check: { checked_at: timestamp, outcome: 'success' },
      },
      created_at: timestamp,
      updated_at: timestamp,
    },
    {
      id: 'alpha-provider',
      name: 'Alpha Service',
      vendor: 'openai-codex',
      protocol: 'open-responses',
      base_url: 'https://alpha.example/v1',
      proxy_mode: 'none',
      channel: 'codex',
      configured_credential_fields: [],
      is_enabled: false,
      cost_plan: {
        id: 'alpha-plan',
        provider_id: 'alpha-provider',
        effective_from: 0,
        basis: 'subscription',
        period: 'month',
        price: { amount: '20', currency: 'usd' },
        created_at: timestamp,
      },
      model_inventory: {
        total: 3,
        available: 0,
        route_purposes: [],
        in_progress: false,
        last_check: { checked_at: timestamp, outcome: 'failure' },
      },
      created_at: timestamp,
      updated_at: timestamp,
    },
  ]
  const routeTarget = (providerId: string) => ({
    id: `target-${providerId}`,
    backend_kind: 'provider',
    provider_id: providerId,
  })
  const usd = { kind: 'usd', symbol: '$' }
  const linkedRoutes = [
    // 同一模型有两个 Target 指向同一供应商，只算一个关联模型。
    { id: 'route-a', model_id: 'model-a', targets: [routeTarget('zeta-provider'), routeTarget('zeta-provider')] },
    { id: 'route-b', model_id: 'model-b', targets: [routeTarget('zeta-provider')] },
    { id: 'route-c', model_id: 'model-c', targets: [routeTarget('other-provider')] },
  ]
  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({ json: { data: routePage(configuredProviders) } })
  })
  await page.route('**/api/v1/models', async (route) => {
    await route.fulfill({ json: { data: routePage(linkedRoutes) } })
  })
  await page.route('**/api/v1/stats/providers**', async (route) => {
    await route.fulfill({
      json: {
        data: [
          {
            provider_id: 'zeta-provider',
            deleted: false,
            provider: 'Zeta Service',
            upstream_request_count: 4,
            upstream_error_count: 0,
            avg_duration_ms: 100,
            avg_output_tps: 10,
            currency: usd,
            cost: { amount: '12.5', known_count: 4, unknown_count: 0 },
            subscription: null,
            allocated_cost: { amount: '12.5', known_count: 4, unknown_count: 0 },
          },
          {
            provider_id: 'alpha-provider',
            deleted: false,
            provider: 'Alpha Service',
            upstream_request_count: 3,
            upstream_error_count: 2,
            avg_duration_ms: 100,
            avg_output_tps: 10,
            currency: usd,
            cost: { amount: '50', known_count: 3, unknown_count: 0 },
            subscription: {
              cost: { amount: '20', known_count: 0, unknown_count: 0 },
              usage_equivalent_cost: { amount: '50', known_count: 3, unknown_count: 0 },
              multiple: '2.5',
            },
            allocated_cost: { amount: '20', known_count: 3, unknown_count: 0 },
          },
        ],
      },
    })
  })

  await page.setViewportSize({ width: 1279, height: 800 })
  await page.goto('/providers')

  const table = page.getByRole('table', { name: 'Connected AI providers' })
  await expect(table.getByRole('row')).toHaveCount(3)
  for (const name of ['Provider', 'Status', 'Available models', 'Cost · 30 days']) {
    await expect(table.getByRole('columnheader', { name: new RegExp(name) })).toHaveCount(1)
  }
  // Base URL 与认证方式不再占列，但 Base URL 仍可搜索，详情页保留完整信息。
  await expect(table.getByRole('columnheader', { name: /Base URL|Authentication|Protocol|Linked models/ })).toHaveCount(
    0,
  )
  await expect(table).not.toContainText('https://zeta.example/v1')

  const zeta = table.getByRole('row', { name: /Zeta Service/ })
  await expect(table).not.toContainText('openai-compatible')
  await expect(zeta).toContainText('24h · Upstream requests: 4')
  await expect(zeta).not.toContainText(/errors/i)
  await expect(zeta.getByRole('link', { name: '1', exact: true })).toHaveAttribute(
    'href',
    '/admin/providers/zeta-provider?view=models',
  )
  await expect(zeta).toContainText('$12.50')
  const alpha = table.getByRole('row', { name: /Alpha Service/ })
  await expect(alpha.getByRole('link', { name: '0', exact: true })).toHaveAttribute(
    'href',
    '/admin/providers/alpha-provider?view=models',
  )
  await expect(alpha).toContainText('Sync failed')
  await expect(alpha).toContainText('Errors: 2')
  await expect(alpha).toContainText('$20.00 / mo')
  await expect(alpha).toContainText('Usage cost ÷ subscription cost: 2.50×')

  // 窄屏列表有自己的搜索框（桌面宽度下隐藏），按可访问树取可见的那一个。
  const search = page.getByRole('textbox', { name: 'Search providers…' })
  await search.fill('open-responses')
  await expect(table.getByRole('row')).toHaveCount(2)
  await expect(table).toContainText('Alpha Service')
  await expect(table).not.toContainText('Zeta Service')
  await search.fill('zeta.example')
  await expect(table.getByRole('row')).toHaveCount(2)
  await expect(table).toContainText('Zeta Service')
  await search.fill('__missing__')
  await expect(page.getByRole('button', { name: 'Clear search and filters' })).toBeVisible()
  await search.fill('')

  const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
  await expect(header.getByRole('status')).toHaveText('2 total')
  await expect(page.getByRole('button', { name: 'Columns', exact: true })).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Sort', exact: true })).toHaveCount(0)

  await page.getByRole('button', { name: 'View', exact: true }).click()
  await page.getByRole('menuitemcheckbox', { name: 'Cost · 30 days' }).click()
  await expect(table.getByRole('columnheader', { name: /Cost · 30 days/ })).toHaveCount(0)

  await page.reload()
  await expect(table.getByRole('columnheader', { name: /Cost · 30 days/ })).toHaveCount(0)
  await table.getByRole('button', { name: 'Sort Available models descending' }).click()
  await expect(table.getByRole('row').nth(1)).toContainText('Zeta Service')
  await table.getByRole('button', { name: 'Sort Available models ascending' }).click()
  await expect(table.getByRole('row').nth(1)).toContainText('Alpha Service')
  await page.route('**/api/v1/providers/zeta-provider/models', (route) =>
    route.fulfill({ json: { data: { ...routePage([]) } } }),
  )
  await zeta.getByRole('link', { name: '1', exact: true }).click()
  await expect(page.getByRole('link', { name: 'Upstream models', exact: true })).toHaveAttribute('aria-current', 'page')
  await expect(page.getByRole('link', { name: /Linked models.*2/ })).toHaveAttribute(
    'href',
    '/admin/providers/zeta-provider?view=routes',
  )
})

test('provider editor selects a service before validating its configuration', async ({ page }) => {
  let previewAttempts = 0
  await page.route('**/api/v1/providers/actions/configuration-preview', async (route) => {
    previewAttempts += 1
    const input = route.request().postDataJSON() as { base_url: string }
    await route.fulfill({
      json: {
        data: {
          base_url: input.base_url,
          issues:
            previewAttempts === 1
              ? [
                  {
                    field: 'apiKey',
                    code: 'credential_rejected',
                    message: { 'en-US': 'Use a valid fixture credential.', 'zh-CN': '请使用有效的测试凭据。' },
                  },
                ]
              : [],
          network_permissions: [],
        },
      },
    })
  })
  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()

  await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Connect', exact: true })).toHaveCount(0)
  const searchInput = page.locator('[data-provider-toolbar] input')
  await expect(searchInput).toBeVisible()
  const refreshButton = page.getByRole('button', { name: 'Reload providers' })
  await expect(refreshButton).toBeVisible()
  await refreshButton.click()
  await expect(page.getByRole('button', { name: /^OpenAI Compatible / })).toBeVisible()
  await expect(page.getByRole('button', { name: /^OpenAI API key$/ })).toBeVisible()
  await expect(page.getByRole('button', { name: /OpenAI.*Codex.*OAuth account/ })).toBeVisible()

  await searchInput.fill('OpenAI')
  await expect(page.getByRole('button', { name: /^OpenAI API key$/ })).toBeVisible()
  await expect(page.getByRole('button', { name: /OpenAI.*Codex.*OAuth account/ })).toBeVisible()
  await expect(page.getByRole('tab', { name: 'Choose provider' })).toHaveAttribute('aria-selected', 'true')
  const openAiOption = page.getByRole('button', { name: /^OpenAI API key$/ })
  const codexOption = page.getByRole('button', { name: /OpenAI.*Codex.*OAuth account/ })
  await openAiOption.focus()
  await openAiOption.press('ArrowRight')
  await expect(codexOption).toBeFocused()

  await searchInput.fill('__missing_provider__')
  await expect(page.getByText('No matching providers', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Clear search' }).click()
  await expect(page.getByText('No matching providers', { exact: true })).toHaveCount(0)

  const compatibleOption = page.getByRole('button', { name: /^OpenAI Compatible / })
  await compatibleOption.click()

  await expect(page.getByRole('heading', { name: 'Connection details' })).toBeVisible()
  const providerForm = page.locator('form.route-overlay-form')
  const baseUrl = page.getByLabel('Base URL')
  const connect = page.getByRole('button', { name: 'Connect', exact: true })
  const apiKey = page.getByLabel('API key', { exact: true })
  await expect.poll(() => providerForm.evaluate((form: HTMLFormElement) => form.checkValidity())).toBe(false)
  await baseUrl.fill('https://custom.example/v1')
  await apiKey.fill('fixture-only-provider-secret')
  await expect.poll(() => providerForm.evaluate((form: HTMLFormElement) => form.checkValidity())).toBe(true)
  await expect(connect).toBeEnabled()
  await connect.click()
  await expect(page.getByText('Use a valid fixture credential.')).toBeVisible()
  await expect(apiKey).toHaveValue('fixture-only-provider-secret')
  await apiKey.fill('fixture-only-provider-secret-corrected')
  await expect(page.getByText('Use a valid fixture credential.')).toHaveCount(0)
  await expect(connect).toBeEnabled()
  await page.getByRole('button', { name: 'Show secret', exact: true }).click()
  await expect(apiKey).toHaveAttribute('type', 'text')
  await expect(apiKey).toHaveValue('fixture-only-provider-secret-corrected')

  // 已有草稿时返回选择服务先确认；确认放弃后换服务才清空凭据。
  await page.getByRole('tab', { name: 'Choose provider' }).click()
  await page
    .getByRole('alertdialog', { name: 'Discard unsaved changes?' })
    .getByRole('button', { name: 'Discard changes' })
    .click()
  await page.getByRole('button', { name: /^OpenAI Compatible / }).click()
  await expect(apiKey).toHaveAttribute('type', 'password')
  await expect(apiKey).toHaveValue('')
})

test('Provider draft submission locks editing and dismissal until a failed write settles', async ({ page }) => {
  const previewGate = Promise.withResolvers<void>()
  const writeGate = Promise.withResolvers<void>()
  let previewStarted = false
  let writes = 0
  await page.route('**/api/v1/providers/actions/configuration-preview', async (route) => {
    previewStarted = true
    const input = route.request().postDataJSON() as { base_url: string }
    await previewGate.promise
    await route.fulfill({ json: { data: { base_url: input.base_url, issues: [], network_permissions: [] } } })
  })
  await page.route('**/api/v1/providers', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback()
    writes += 1
    await writeGate.promise
    await route.fulfill({ status: 422, json: { error: 'Fixture write rejected' } })
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /^OpenAI Compatible / }).click()
  const name = page.getByLabel('Connection name', { exact: true })
  const baseUrl = page.getByLabel('Base URL', { exact: true })
  const secret = page.getByLabel('API key', { exact: true })
  await name.fill('Unsubmitted fixture')
  await baseUrl.fill('https://fixture.example/v1')
  await secret.fill('fixture-only-provider-secret')
  await page.getByRole('button', { name: 'Connect', exact: true }).click()
  try {
    await expect.poll(() => previewStarted).toBe(true)
    await expect(name).toBeDisabled()
    await expect(baseUrl).toBeDisabled()
    await expect(secret).toBeDisabled()
    await expect(page.getByRole('spinbutton', { name: 'Request limit', exact: true })).toBeDisabled()
    await expect(page.locator('label').filter({ hasText: /^Request limit$/ })).toHaveCSS('opacity', '0.5')
    await expect(page.getByRole('combobox', { name: 'Proxy' })).toBeDisabled()
    await expect(page.getByRole('button', { name: 'Back', exact: true })).toBeDisabled()
    await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
    await expect(page.getByRole('button', { name: 'Close provider setup' })).toBeDisabled()
    await expect(page.getByRole('tab', { name: 'Choose provider' })).toBeDisabled()
    await page.keyboard.press('Escape')
    await expect(page.getByRole('heading', { name: 'Connection details' })).toBeVisible()
    await page.mouse.click(5, 400)
    await expect(page.getByRole('heading', { name: 'Connection details' })).toBeVisible()
    expect(writes).toBe(0)

    previewGate.resolve()
    await expect.poll(() => writes).toBe(1)
    await expect(name).toBeDisabled()
    await expect(page.locator('form button[type="submit"]')).toBeDisabled()
    writeGate.resolve()
    await expect(name).toBeEnabled()
    await expect(name).toHaveValue('Unsubmitted fixture')
    await expect(baseUrl).toHaveValue('https://fixture.example/v1')
    await expect(secret).toHaveValue('fixture-only-provider-secret')
    await expect(page.getByText(/Request failed/)).toBeVisible()
    expect(writes).toBe(1)
    // 写入失败后草稿仍在：取消先确认，放弃后才关闭。
    await page.getByRole('button', { name: 'Cancel', exact: true }).click()
    await page
      .getByRole('alertdialog', { name: 'Discard unsaved changes?' })
      .getByRole('button', { name: 'Discard changes' })
      .click()
    await expect(page.getByRole('heading', { name: 'Connection details' })).toHaveCount(0)
  } finally {
    previewGate.resolve()
    writeGate.resolve()
  }
})

const credentialProvider = {
  id: 'credential-provider',
  name: 'Credential Provider',
  vendor: 'openai',
  channel: 'default',
  protocol: 'openai-compatible',
  base_url: 'https://credential.example/v1',
  proxy_mode: 'none',
  vendor_options: {},
  configured_credential_fields: ['api_key'],
  is_enabled: true,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

test('editing a Provider blocks saving unrecognized mid-conversation settings on a non-custom vendor', async ({
  page,
}) => {
  const provider = {
    ...credentialProvider,
    vendor_options: { mid_conversation_system: 'native', api_key: 'legacy-option' },
  }
  const writes: string[] = []
  page.on('request', (request) => {
    if (request.method() === 'PATCH' && new URL(request.url()).pathname.startsWith('/api/v1/providers/')) {
      writes.push(request.url())
    }
  })
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  await page.goto(`/providers/${provider.id}?view=connection`)
  await expect(page.getByLabel('API key', { exact: true })).toBeVisible()
  const warning = page.getByRole('alert').filter({ hasText: 'Saved settings unrecognized by current plugin' })
  await expect(warning).toBeVisible()
  await expect(warning).toContainText('mid_conversation_system')
  await expect(warning).toContainText('api_key')
  const apiKey = page.getByLabel('API key', { exact: true })
  await expect(apiKey).toHaveValue('')
  await expect(page.getByLabel('Mid-conversation instructions')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Save connection' })).toBeDisabled()
  const endpoint = `**/api/v1/providers/${provider.id}/test`
  await page.route(endpoint, (route) => route.fulfill({ json: { data: { status: 'unsupported' } } }))
  const check = async (credentials: Record<string, string>) => {
    const pending = page.waitForRequest(endpoint)
    await page.getByRole('button', { name: 'Test connection', exact: true }).click()
    const request = await pending
    expect(request.method()).toBe('POST')
    expect(request.postDataJSON()).toEqual({
      configuration: {
        provider_id: provider.id,
        vendor_id: provider.vendor,
        channel: provider.channel,
        protocol: provider.protocol,
        base_url: provider.base_url,
        options: {},
        credentials,
      },
      proxy_mode: provider.proxy_mode,
    })
    await expect(page.getByText('Configuration checked.', { exact: false })).toBeVisible()
  }
  await check({})
  await apiKey.fill('new-input')
  await check({ api_key: 'new-input' })
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
  await expect(apiKey).toHaveValue('')
  await check({})
  expect(writes).toEqual([])
  await expect(warning).toBeVisible()
  await expect(page.getByRole('button', { name: 'Save connection' })).toBeDisabled()
})

test('connection edits clear an existing provider RPM limit only on explicit save', async ({ page }) => {
  let provider = { ...credentialProvider, rpm_limit: 30 as number | null }
  const writes: unknown[] = []
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  await page.route('**/api/v1/providers/credential-provider', (route) => {
    const request = route.request()
    if (request.method() === 'PATCH') {
      const body = request.postDataJSON()
      writes.push(body)
      if ('rpm_limit' in body) provider = { ...provider, rpm_limit: body.rpm_limit }
    }
    return route.fulfill({ json: { data: provider } })
  })
  await page.goto('/providers/credential-provider?view=connection')
  const rpm = page.getByRole('spinbutton', { name: 'Request limit', exact: true })
  const save = page.getByRole('button', { name: 'Save connection', exact: true })
  const label = page.locator('label').filter({ hasText: /^Request limit$/ })
  await expect(label).toHaveCSS('opacity', '1')
  await expect(rpm).toHaveValue('30')
  await rpm.fill('2.5')
  await expect(label).toHaveCSS('opacity', '1')
  await expect(rpm).toHaveAccessibleDescription(/Enter a positive whole number or leave blank\./)
  await expect(save).toBeDisabled()
  await rpm.fill('')
  expect(writes).toEqual([])
  await save.click()
  await expect.poll(() => writes.length).toBe(1)
  expect(writes[0]).toHaveProperty('rpm_limit', null)
  await expect(save).toBeEnabled()
  await expect(rpm).toHaveValue('')
  await rpm.fill('12')
  await save.click()
  await expect.poll(() => writes.length).toBe(2)
  expect(writes[1]).toHaveProperty('rpm_limit', 12)
  await expect(rpm).toHaveValue('12')
})

test('editing a Provider keeps saved credentials write-only', async ({ page }) => {
  let updateBody: Record<string, unknown> | undefined
  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([credentialProvider]) } })
      return
    }
    if (path === '/providers/credential-provider/models' && request.method() === 'GET') {
      await route.fulfill({
        json: {
          data: {
            ...routePage([
              {
                id: 'test-model',
                name: 'GPT Test',
                available: true,
                source_kind: 'discovered',
                snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
                selection_policy: 'auto',
                specification: { limit: { context: 128000 }, modalities: null },
                revision: 1,
              },
            ]),
          },
        },
      })
      return
    }
    if (path === '/providers/credential-provider' && request.method() === 'PATCH') {
      updateBody = request.postDataJSON()
      await route.fulfill({ json: { data: credentialProvider } })
      return
    }
    await route.fallback()
  })

  await page.goto('/providers/credential-provider?view=connection')
  await expect(page.getByRole('heading', { name: credentialProvider.name })).toBeVisible()
  await expect(page.getByRole('link', { name: 'Upstream models' })).toBeVisible()
  await expect(page.getByLabel('API key', { exact: true })).toHaveValue('')
  await expect(page.getByLabel('Mid-conversation instructions')).toHaveCount(0)
  await page.getByRole('button', { name: 'Save connection' }).click()

  await expect.poll(() => updateBody).toBeDefined()
  expect(updateBody).not.toHaveProperty('adapter_credentials')
  expect(updateBody).not.toHaveProperty('vendor')
  expect(updateBody).not.toHaveProperty('channel')
  expect(updateBody).toMatchObject({ vendor_options: {} })
  expect(updateBody).not.toHaveProperty('rpm_limit')
  expect(updateBody).not.toHaveProperty('vendor_options.mid_conversation_system')
  expect(updateBody).not.toHaveProperty('options')
})

test.describe('Mid-conversation instructions', () => {
  test.beforeEach(async ({ page }) => {
    const common = {
      plugin: { id: 'base', name: 'Base' },
      channels: [
        {
          id: 'default',
          name: { 'en-US': 'Default' },
          protocol: 'openai-compatible',
          default_base_url: 'https://fixture.invalid/v1',
          capabilities: ['infer', 'config_validation'],
        },
      ],
      capabilities: ['infer', 'config_validation'],
    }
    const data = [
      {
        ...common,
        provider_id: 'custom',
        display_name: 'Custom',
        config_fields: [midConversationField],
        config_groups: [{ id: 'advanced', label: { 'en-US': 'Advanced', 'zh-CN': '高级设置' } }],
      },
      { ...common, provider_id: 'openai', display_name: 'OpenAI', config_fields: [], config_groups: [] },
    ]
    await page.route('**/api/v1/vendors*', (route) => route.fulfill({ json: { data: routePage(data) } }))
  })

  test('creates with auto, restores the saved role and updates all three modes', async ({ page }) => {
    const provider = {
      id: 'custom-connection',
      name: 'Custom',
      vendor: 'custom',
      channel: 'default',
      protocol: 'openai-compatible',
      base_url: 'https://fixture.invalid/v1',
      proxy_mode: 'system',
      vendor_options: { mid_conversation_system: 'auto' },
      configured_credential_fields: [],
      is_enabled: true,
      created_at: '2026-01-01T00:00:00Z',
      updated_at: '2026-01-01T00:00:00Z',
    }
    const creates: unknown[] = []
    const updates: unknown[] = []
    await page.route('**/api/v1/providers', (route) => {
      const request = route.request()
      if (request.method() === 'GET')
        return route.fulfill({ json: { data: routePage(creates.length ? [provider] : []) } })
      if (request.method() !== 'POST') return route.fallback()
      const body = request.postDataJSON()
      creates.push(body)
      provider.vendor_options = body.vendor_options
      return route.fulfill({ json: { data: provider } })
    })
    await page.route(`**/api/v1/providers/${provider.id}`, (route) => {
      const request = route.request()
      if (request.method() !== 'PATCH') return route.fallback()
      const body = request.postDataJSON()
      updates.push(body)
      provider.vendor_options = body.vendor_options
      return route.fulfill({ json: { data: provider } })
    })
    await page.goto('/providers')
    await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
    await page.getByRole('button', { name: /^Custom / }).click()
    const field = page.getByRole('group', { name: 'Advanced' }).getByLabel('Mid-conversation instructions')
    await expect(field).toContainText('Automatic')
    await field.click()
    await page.getByRole('option', { name: 'Native roles' }).click()
    await expect(field).toContainText('Native roles')
    await page.getByLabel('Connection name').fill('Discarded name')
    await page.getByLabel('Base URL', { exact: true }).fill('https://discarded.invalid/v1')
    await page.getByRole('tab', { name: 'Choose provider' }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
    await page.getByRole('tab', { name: 'Connection details' }).click()
    await expect(field).toContainText('Automatic')
    await expect(page.getByLabel('Connection name')).toHaveValue(provider.name)
    await expect(page.getByLabel('Base URL', { exact: true })).toHaveValue(provider.base_url)
    const preview = page.waitForRequest('**/api/v1/providers/actions/configuration-preview')
    await page.getByRole('button', { name: 'Connect', exact: true }).click()
    expect((await preview).postDataJSON().options).toEqual({ mid_conversation_system: 'auto' })
    await expect
      .poll(() => creates)
      .toEqual([
        {
          name: provider.name,
          source: {
            type: 'custom',
            vendor: provider.vendor,
            channel: provider.channel,
            protocol: provider.protocol,
            base_url: provider.base_url,
          },
          credential: { type: 'none' },
          proxy_mode: provider.proxy_mode,
          vendor_options: { mid_conversation_system: 'auto' },
        },
      ])
    expect(updates).toHaveLength(0)
    await expect(page).toHaveURL(/\/providers\/custom-connection/)
    await page.goto(`/providers/${provider.id}?view=connection`)
    for (const [mode, label] of [
      ['native', 'Native roles'],
      ['user_reminder', 'User reminders'],
      ['auto', 'Automatic'],
    ]) {
      await field.click()
      await page.getByRole('option', { name: label, exact: true }).click()
      const index = updates.length
      await page.getByRole('button', { name: 'Save connection' }).click()
      await expect
        .poll(() => updates[index])
        .toEqual({
          name: provider.name,
          base_url: provider.base_url,
          proxy_mode: provider.proxy_mode,
          vendor_options: { mid_conversation_system: mode },
        })
      await expect(page.getByRole('button', { name: 'Save connection' })).toBeEnabled()
      await page.reload()
      await expect(field).toContainText(label)
    }
    expect(creates).toHaveLength(1)
    expect(updates).toHaveLength(3)
    await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
    await page.reload()
    const localized = page.getByRole('group', { name: '高级设置' }).getByLabel('对话内指令')
    await expect(localized).toContainText('自动')
    await localized.click()
    await expect(page.getByRole('option', { name: '原生角色' })).toBeVisible()
    await expect(page.getByRole('option', { name: '用户提醒' })).toBeVisible()
  })

  test('switching away from custom removes the override from preview and create', async ({ page }) => {
    await page.goto('/providers')
    await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
    await page.getByRole('button', { name: /^Custom / }).click()
    const field = page.getByLabel('Mid-conversation instructions')
    await field.click()
    await page.getByRole('option', { name: 'Native roles' }).click()
    await expect(field).toContainText('Native roles')
    await page.getByRole('tab', { name: 'Choose provider' }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
    await page.getByRole('button', { name: /^OpenAI API key$/ }).click()
    await expect(page.getByLabel('Connection name')).toHaveValue('OpenAI')
    await expect(field).toHaveCount(0)
    const preview = page.waitForRequest('**/api/v1/providers/actions/configuration-preview')
    const create = page.waitForRequest(
      (req) => new URL(req.url()).pathname === '/api/v1/providers' && req.method() === 'POST',
    )
    await page.getByRole('button', { name: 'Connect', exact: true }).click()
    const configuration = (await preview).postDataJSON()
    expect(configuration.vendor_id).toBe('openai')
    expect(configuration.options).toEqual({})
    const body = (await create).postDataJSON()
    expect(body.source.vendor).toBe('openai')
    expect(body.vendor_options).toEqual({})
    expect(body).not.toHaveProperty('options')
  })
})

test('Provider configuration follows plugin field visibility conditions', async ({ page }) => {
  const provider = {
    id: 'conditional-provider',
    name: 'Conditional Provider',
    vendor: 'fixture.conditional',
    channel: 'default',
    protocol: '',
    base_url: 'https://conditional.example',
    proxy_mode: 'none',
    vendor_options: { mode: 'basic' },
    configured_credential_fields: [],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  await page.route('**/api/v1/vendors*', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          {
            provider_id: provider.vendor,
            plugin: { id: provider.vendor, name: 'Conditional fixture plugin' },
            catalog_id: null,
            display_name: 'Conditional fixture',
            description: 'Exercises conditional configuration fields.',
            channels: [
              {
                id: provider.channel,
                name: { 'en-US': 'Default', 'zh-CN': '默认' },
                description: null,
                auth: null,
                protocol: null,
                default_base_url: null,
                capabilities: ['config_validation'],
                model_capabilities: [],
              },
            ],
            capabilities: ['config_validation'],
            config_fields: [
              {
                key: 'mode',
                label: { 'en-US': 'Connection mode', 'zh-CN': '连接模式' },
                kind: {
                  type: 'enum',
                  options: [
                    { value: 'basic', label: { 'en-US': 'Basic', 'zh-CN': '基础' } },
                    { value: 'advanced', label: { 'en-US': 'Advanced', 'zh-CN': '高级' } },
                  ],
                },
                required: true,
                default_json: 'basic',
                secret: false,
              },
              {
                key: 'endpoint_label',
                label: { 'en-US': 'Endpoint label', 'zh-CN': '端点标签' },
                kind: { type: 'string', multiline: false },
                required: true,
                secret: false,
                group: 'advanced',
                visible_when: { field: 'mode', equals: 'advanced' },
              },
            ],
            config_groups: [{ id: 'advanced', label: { 'en-US': 'Advanced settings', 'zh-CN': '高级设置' } }],
            network: { base_url_field: null, extra_origins: [], field_origins: [] },
            data_compat: {
              config_fields_format: 1,
              private_state_format: 1,
              credentials_format: 1,
              model_metadata_format: 1,
            },
          },
        ]),
      },
    })
  })
  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({ json: { data: routePage([provider]) } })
  })

  await page.goto(`/providers/${provider.id}?view=connection`)
  await expect(page.getByLabel('Endpoint label', { exact: true })).toHaveCount(0)
  await page.getByLabel('Connection mode', { exact: true }).click()
  await page.getByRole('option', { name: 'Advanced', exact: true }).click()
  await expect(page.getByRole('group', { name: 'Advanced settings' })).toBeVisible()
  await expect(page.getByLabel('Endpoint label', { exact: true })).toBeVisible()
  await page.getByLabel('Connection mode', { exact: true }).click()
  await page.getByRole('option', { name: 'Basic', exact: true }).click()
  await expect(page.getByLabel('Endpoint label', { exact: true })).toHaveCount(0)
})

test('OAuth Provider connection view reconnects the saved vendor channel', async ({ page }) => {
  const provider = {
    id: 'oauth-provider',
    name: 'Codex Account',
    vendor: 'openai-codex',
    protocol: 'open-responses',
    base_url: 'https://api.openai.com/v1',
    proxy_mode: 'none',
    channel: 'codex',
    vendor_options: { mid_conversation_system: 'native' },
    configured_credential_fields: [],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    await route.fallback()
  })

  await page.goto(`/providers/${provider.id}?view=connection`)
  await expect(page.getByRole('heading', { name: provider.name })).toBeVisible()
  const initRequest = page.waitForRequest(
    (request) => request.url().endsWith('/api/v1/oauth/sessions/init') && request.method() === 'POST',
  )
  const popupPromise = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in again' }).click()
  const popup = await popupPromise
  await popup.close()
  const configuration = {
    provider_id: provider.id,
    vendor_id: provider.vendor,
    channel: provider.channel,
    proxy_mode: provider.proxy_mode,
    protocol: provider.protocol,
    base_url: provider.base_url,
    options: {},
    credentials: {},
  }
  expect((await initRequest).postDataJSON()).toEqual({ ...configuration, callback_mode: 'auto', locale: 'en-US' })
  await expect(page.getByText('Waiting for authorization…')).toBeVisible()
  await page.getByRole('button', { name: 'Cancel sign-in' }).click()
  await expect(page.getByRole('button', { name: 'Sign in again' })).toBeVisible()
  await page.getByRole('tab', { name: 'Refresh token', exact: true }).click()
  await page.getByRole('textbox', { name: 'Refresh token', exact: true }).fill('fixture-input')
  const refresh = page.waitForRequest('**/api/v1/oauth/sessions/refresh-token')
  await page.getByRole('button', { name: 'Verify & authorize', exact: true }).click()
  const refreshRequest = await refresh
  expect(refreshRequest.method()).toBe('POST')
  expect(refreshRequest.postDataJSON()).toEqual({ ...configuration, refresh_token: 'fixture-input' })
  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Save connection' })).toBeDisabled()
})

for (const mode of [
  'oauth',
  'api-key',
  'binding-failure',
  'refresh-failure',
  'get-failure',
  'unknown',
  'unchecked-unknown',
  'unchecked-failure',
]) {
  test(`Duplicate provider waits for Connect and uses fresh credentials (${mode})`, async ({ page, context }) => {
    const oauth = mode === 'oauth'
    const copyTargets = mode !== 'api-key' && !mode.startsWith('unchecked')
    const unknown = mode.endsWith('unknown')
    const source = {
      id: 'original',
      name: 'Original',
      vendor: oauth ? 'openai-codex' : 'custom',
      rpm_limit: 90,
      channel: oauth ? 'codex' : 'default',
      protocol: oauth ? 'open-responses' : 'openai-compatible',
      base_url: 'https://fixture.invalid/v1',
      proxy_mode: 'none',
      is_enabled: true,
      vendor_options: {
        device_id: 'private-device',
        token: 'private-token',
        ...(!oauth && { mid_conversation_system: 'native' }),
      },
      configured_credential_fields: ['api_key'],
      created_at: '2026-01-01T00:00:00Z',
      updated_at: '2026-01-01T00:00:00Z',
    }
    const copy = { ...source, id: 'connected', name: 'Renamed', rpm_limit: 15, vendor_options: {} }
    const providers: Array<typeof source | typeof copy> = [source]
    if (!oauth) {
      await page.route('**/api/v1/vendors', (route) =>
        route.fulfill({
          json: {
            data: routePage([
              {
                provider_id: source.vendor,
                plugin: { id: 'base', name: 'Base' },
                display_name: 'Custom',
                channels: [
                  {
                    id: source.channel,
                    name: { 'en-US': 'Default' },
                    capabilities: ['infer', 'model_discovery'],
                    protocols: [source.protocol, 'open-responses'].map((value) => ({
                      value,
                      label: { 'en-US': value },
                    })),
                  },
                ],
                config_fields: [
                  {
                    key: 'api_key',
                    label: { 'en-US': 'API key' },
                    kind: { type: 'string', multiline: false },
                    secret: true,
                    required: true,
                  },
                  midConversationField,
                ],
                config_groups: [{ id: 'advanced', label: { 'en-US': 'Advanced' } }],
                capabilities: ['infer', 'model_discovery'],
              },
            ]),
          },
        }),
      )
    }
    const refreshStarted = Promise.withResolvers<void>()
    const refresh = Promise.withResolvers<void>()
    let attempts = 0
    let requestId = ''
    let getFailed = false
    const connectPath = '/providers/original/connect-copy'
    const publish = '/providers/actions/publish-bindings'
    const writes: string[] = []
    let submitted: unknown
    await page.route('**/api/v1/providers**', async (route) => {
      const request = route.request()
      const path = new URL(request.url()).pathname.replace('/api/v1', '')
      if (request.method() === 'GET') {
        if (path === `/providers/original/copies/${requestId}`)
          return route.fulfill({ json: { data: { provider: copy, request_id: requestId, commit_state: 'committed' } } })
        if (path === '/providers') {
          if (providers.length > 1) {
            refreshStarted.resolve()
            await refresh.promise
            if (mode === 'get-failure' && !getFailed)
              return route.fulfill({ status: 500, json: { error: 'Read failed' } })
          }
          return route.fulfill({ json: { data: routePage(providers) } })
        }
        if (path === '/providers/connected' && providers.length > 1) return route.fulfill({ json: { data: copy } })
        return route.fallback()
      }
      if (path === '/providers/actions/configuration-preview') return route.fallback()
      writes.push(path)
      if (path === publish) return route.fulfill({ status: 204 })
      if (path !== connectPath) return route.fallback()
      const payload = request.postDataJSON()
      submitted = payload
      requestId = payload.request_id
      if (oauth && ++attempts === 1) return route.fulfill({ status: 400, json: { error: 'Name rejected' } })
      if (mode === 'binding-failure' || mode === 'unchecked-failure')
        return route.fulfill({
          status: 409,
          json: { code: 'PROVIDER_MODEL_NOT_FOUND', error: 'Model unavailable', commit_state: 'none' },
        })
      providers.push(copy)
      if (unknown) return route.abort()
      if (mode === 'refresh-failure')
        return route.fulfill({
          status: 500,
          json: {
            code: 'OPERATION_COMMITTED',
            commit_state: 'committed',
            retryable: false,
            message: 'Change committed.',
          },
        })
      return route.fulfill({
        json: { data: { provider: copy, request_id: requestId, commit_state: 'committed', published: true } },
      })
    })
    await page.goto('/providers')
    const open = async () => {
      await page.getByRole('button', { name: 'More actions for Original' }).click()
      await page.getByRole('menuitem', { name: 'Duplicate provider' }).click()
    }
    await open()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Cancel' }).click()
    await open()
    await page.getByLabel('Add this copy to the same models').check()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Next' }).click()
    await expect(page.getByLabel('Connection name')).toHaveValue('Original Copy')
    const rpmLimit = page.getByRole('spinbutton', { name: 'Request limit', exact: true })
    await expect(rpmLimit).toHaveValue('')
    await expect(rpmLimit).toHaveAccessibleDescription(
      'The copy counts requests separately and does not inherit or share the original limit.',
    )
    if (!oauth) await expect(page.getByLabel('Mid-conversation instructions')).toContainText('Native roles')
    await page.keyboard.press('Escape')
    await expect(page.getByLabel('Connection name')).toHaveCount(0)
    await page.getByRole('button', { name: 'Add provider', exact: true }).click()
    await page.getByRole('button', { name: /^OpenAI Compatible / }).click()
    await expect(page.getByLabel('Connection name')).toHaveValue('OpenAI Compatible')
    await expect(page.getByLabel('Base URL', { exact: true })).toHaveValue('')
    await expect(rpmLimit).toHaveValue('')
    await expect(rpmLimit).toHaveAccessibleDescription(
      'All models from this provider share this limit. Leave blank for no limit.',
    )
    await expect(page.getByLabel('Mid-conversation instructions')).toHaveCount(0)
    await expect(page.getByRole('combobox', { name: 'Proxy' })).toContainText('Use system proxy')
    await page.keyboard.press('Escape')
    await open()
    if (copyTargets) await page.getByLabel('Add this copy to the same models').check()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Next' }).click()
    const connect = page.getByRole('button', { name: 'Connect', exact: true })
    if (oauth) {
      await expect(connect).toBeDisabled()
      const ready = Promise.withResolvers<void>()
      await context.route('https://auth.openai.example/authorize', (route) => route.fulfill({ body: 'Sign in' }))
      await page.route('**/oauth/sessions/oauth-session-1/status', async (route) => {
        await ready.promise
        await route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } })
      })
      const init = page.waitForRequest('**/oauth/sessions/init')
      const popup = page.waitForEvent('popup')
      await page.getByRole('button', { name: 'Sign in with OAuth' }).click()
      await (await popup).close()
      expect((await init).postDataJSON()).not.toHaveProperty('provider_id')
      await expect(connect).toBeDisabled()
      ready.resolve()
      await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
    } else {
      await expect(page.locator('#provider-protocol')).toBeDisabled()
      const field = page.getByLabel('API key', { exact: true })
      await expect(field).toHaveValue('')
      await field.fill('fresh-fixture')
    }
    expect(writes).toEqual([])
    if (oauth) {
      await connect.click()
      await expect(page.locator('[data-sonner-toast]').getByText('Request failed', { exact: true })).toBeVisible()
      expect(providers).toEqual([source])
      expect(writes).toEqual([connectPath])
    }
    await page.getByLabel('Connection name').fill('Renamed')
    await rpmLimit.pressSequentially('-')
    await expect(rpmLimit).toHaveAttribute('aria-invalid', 'true')
    await expect(connect).toBeDisabled()
    await rpmLimit.fill('15')
    await connect.click()
    if (mode === 'binding-failure' || mode === 'unchecked-failure') {
      await expect(page.getByText(/This upstream model was not found/)).toBeVisible()
      await expect(connect).toBeEnabled()
      expect(providers).toEqual([source])
      expect(writes).toEqual([connectPath])
      return
    }
    if (!unknown && mode !== 'refresh-failure') {
      await refreshStarted.promise
      await expect(page.getByRole('button', { name: 'Loading Connect' })).toBeDisabled()
      await page.keyboard.press('Escape')
      await expect(page.getByLabel('Connection name')).toBeVisible()
      await page.locator('form.route-overlay-form').evaluate((form: HTMLFormElement) => form.requestSubmit())
    }
    refresh.resolve()
    if (mode.endsWith('failure') || unknown) {
      await expect(
        page
          .getByRole('alert')
          .filter({ hasText: unknown ? 'Could not confirm whether the copy' : 'The copy was saved' }),
      ).toBeVisible()
      await expect(connect).toHaveCount(0)
      await expect(page).toHaveURL(/\/providers$/)
      getFailed = true
      await page.getByRole('button', { name: 'Refresh', exact: true }).last().click()
    }
    await expect(page).toHaveURL(/providers\/connected\?view=models/)
    await expect(page.getByRole('heading', { name: copy.name })).toBeVisible()
    expect(providers).toEqual([source, copy])
    const input = {
      name: 'Renamed',
      rpm_limit: 15,
      vendor_options: oauth ? {} : { mid_conversation_system: 'native' },
      proxy_mode: 'none',
      source: {
        type: 'custom',
        vendor: source.vendor,
        channel: source.channel,
        base_url: source.base_url,
        protocol: source.protocol,
      },
      credential: oauth ? { type: 'none' } : { type: 'fields', values: { api_key: 'fresh-fixture' } },
    }
    expect(requestId).toMatch(/^[a-f0-9-]{36}$/)
    expect(submitted).toEqual({
      request_id: requestId,
      copy_targets: copyTargets,
      ...(oauth ? { session_id: 'oauth-session-1' } : {}),
      input,
    })
    await expect
      .poll(() => writes)
      .toEqual([
        ...(oauth ? [connectPath, connectPath] : [connectPath]),
        ...(mode === 'refresh-failure' || (copyTargets && unknown) ? [publish] : []),
        '/providers/connected/models/sync',
      ])
  })
}

for (const outcome of ['unknown', 'committed', 'stale'] as const) {
  test(`OAuth menu handles ${outcome} without replaying a binding`, async ({ page }) => {
    const provider = {
      id: 'menu-oauth-provider',
      name: 'Expired Codex account',
      vendor: 'openai-codex',
      protocol: 'open-responses',
      base_url: 'https://fixture.invalid/codex',
      proxy_mode: 'system',
      channel: 'codex',
      vendor_options: { workspace: 'keep-existing' },
      configured_credential_fields: [],
      credential_status: 'invalid',
      is_enabled: true,
      created_at: '2026-01-01T00:00:00Z',
      updated_at: '2026-01-01T00:00:00Z',
    }

    if (outcome === 'stale') await page.clock.install()
    let bindings = 0
    let reads = 0
    const ready = Promise.withResolvers<void>()
    await page.route('**/api/v1/providers', (route) => {
      reads++
      if (bindings || (outcome === 'stale' && (reads === 2 || reads === 3)))
        return route.fulfill({ status: 400, json: { error: 'List unavailable' } })
      return route.fulfill({ json: { data: routePage([provider]) } })
    })
    await page.route('**/api/v1/providers/*/oauth/bind', (route) => {
      bindings++
      return outcome === 'stale'
        ? route.fulfill({ json: { data: provider } })
        : route.fulfill({
            status: 500,
            json: { code: 'INTERNAL_ERROR', message: 'Failed', commit_state: outcome, retryable: false },
          })
    })
    await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', async (route) => {
      await ready.promise
      await route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } })
    })
    await page.goto('/providers')
    await page.getByRole('button', { name: `More actions for ${provider.name}` }).click()
    const popup = page.waitForEvent('popup')
    await page.getByRole('menuitem', { name: 'Reauthorize', exact: true }).click()
    await (await popup).close()
    if (outcome === 'stale') {
      await page.clock.fastForward(16000)
      await expect.poll(() => reads).toBeGreaterThanOrEqual(2)
      await expect(page.getByRole('alert').filter({ hasText: 'Providers could not be loaded.' })).toContainText(
        'Request failed',
      )
    }
    ready.resolve()
    const dialog = page.getByRole('dialog')
    if (outcome === 'stale') {
      const refresh = dialog.getByRole('button', { name: 'Refresh', exact: true })
      await expect(refresh).toBeVisible()
      expect(bindings).toBe(0)
      await refresh.click()
    } else {
      await expect(
        page.getByText(
          outcome === 'unknown' ? /Could not confirm whether authorization was saved/ : /Authorization was saved, but/,
        ),
      ).toBeVisible()
      await expect(page.getByText('Provider reauthorized', { exact: true })).toHaveCount(0)
    }
    await expect(dialog).toHaveCount(0)
    await expect.poll(() => bindings).toBe(1)
    expect(reads).toBeGreaterThan(1)
  })
}

test('OAuth service menu reauthorizes without updating the saved connection', async ({ page }) => {
  const provider = {
    id: 'menu-oauth-provider',
    name: 'Expired Codex account',
    vendor: 'openai-codex',
    protocol: 'open-responses',
    base_url: 'https://fixture.invalid/codex',
    proxy_mode: 'system',
    channel: 'codex',
    vendor_options: { workspace: 'keep-existing' },
    configured_credential_fields: [],
    credential_status: 'invalid',
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const providerWrites: string[] = []
  let bindings = 0
  let cancellations = 0
  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (request.method() !== 'GET') providerWrites.push(`${request.method()} ${path}`)
    if (path === '/providers') {
      await route.fulfill({ json: { data: routePage([provider]) } })
    } else if (path === `/providers/${provider.id}/oauth/bind`) {
      bindings += 1
      if (bindings === 1) {
        await route.fulfill({ status: 400, json: { error: 'Fixture binding rejected' } })
        return
      }
      provider.credential_status = 'ok'
      await route.fulfill({ json: { data: null } })
    } else {
      await route.fallback()
    }
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', async (route) => {
    await route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } })
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/cancel', async (route) => {
    cancellations += 1
    await route.fulfill({ json: { data: null } })
  })
  await page.goto('/providers')
  await page.getByRole('button', { name: `More actions for ${provider.name}` }).click()
  const initRequest = page.waitForRequest((request) => request.url().endsWith('/oauth/sessions/init'))
  const popup = page.waitForEvent('popup')
  await page.getByRole('menuitem', { name: 'Reauthorize', exact: true }).click()
  await (await popup).close()
  expect((await initRequest).postDataJSON()).toEqual({
    provider_id: provider.id,
    vendor_id: provider.vendor,
    channel: provider.channel,
    base_url: provider.base_url,
    protocol: provider.protocol,
    proxy_mode: 'system',
    callback_mode: 'auto',
    locale: 'en-US',
    options: {},
    credentials: {},
  })
  await expect.poll(() => bindings).toBe(1)
  const authorization = page.getByRole('dialog')
  await expect(authorization.getByRole('alert')).toContainText('Request failed')
  expect(provider.credential_status).toBe('invalid')
  await authorization.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect.poll(() => bindings).toBe(2)
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(page.getByRole('status').filter({ hasText: 'Credential invalid' })).toHaveCount(0)
  expect(providerWrites).toEqual([
    `POST /providers/${provider.id}/oauth/bind`,
    `POST /providers/${provider.id}/oauth/bind`,
  ])
  expect(cancellations).toBe(0)
})

test('Provider list tests the saved connection over POST and localizes the failed stage', async ({ page }) => {
  const provider = {
    id: 'list-check-provider',
    name: 'List Check Provider',
    vendor: 'openai',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://fixture.invalid/v1',
    proxy_mode: 'none',
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  const requests: Array<{ method: string; body: unknown }> = []
  await page.route('**/api/v1/providers/list-check-provider/test', async (route) => {
    requests.push({ method: route.request().method(), body: route.request().postDataJSON() })
    await route.fulfill({
      json: { data: { status: 'failed', stage: 'upstream', code: 'rate_limited', upstream_status: 429, issues: [] } },
    })
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: `More actions for ${provider.name}` }).click()
  await page.getByRole('menuitem', { name: 'Test connection', exact: true }).click()
  await expect(page.getByText(/Upstream.*429/)).toBeVisible()
  expect(requests).toEqual([{ method: 'POST', body: {} }])
})

test('OAuth Provider connection view waits for Save connection after authorization completes', async ({ page }) => {
  const provider = {
    id: 'oauth-provider',
    name: 'Codex Account',
    vendor: 'openai-codex',
    protocol: 'open-responses',
    base_url: 'https://api.openai.com/v1',
    proxy_mode: 'none',
    channel: 'codex',
    vendor_options: {},
    configured_credential_fields: [],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  let updateBody: Record<string, unknown> | undefined
  let bindBody: Record<string, unknown> | undefined
  await page.route('**/api/v1/providers/oauth-provider/oauth', async (route) => {
    expect(route.request().method()).toBe('PATCH')
    const { session_id, input } = route.request().postDataJSON()
    bindBody = { session_id }
    updateBody = input
    await route.fulfill({
      json: { data: { provider, provider_id: provider.id, session_id, commit_state: 'committed' } },
    })
  })
  await page.route('**/api/v1/providers', async (route) => {
    if (route.request().method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    await route.fallback()
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', async (route) => {
    await route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } })
  })

  await page.goto(`/providers/${provider.id}?view=connection`)
  await expect(page.getByRole('heading', { name: provider.name })).toBeVisible()
  const popupPromise = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in again' }).click()
  await (await popupPromise).close()

  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
  expect(updateBody).toBeUndefined()
  expect(bindBody).toBeUndefined()

  await page.getByRole('button', { name: 'Save connection', exact: true }).click()
  await expect.poll(() => updateBody).toMatchObject({ base_url: provider.base_url })
  await expect.poll(() => bindBody).toEqual({ session_id: 'oauth-session-1' })
  await expect(page.locator('[data-sonner-toast]')).toContainText('Connection settings saved')
})

test('Provider draft keeps partial save failure visible and blocks navigation during OAuth binding', async ({
  page,
}) => {
  const provider = {
    id: 'partial-provider',
    name: 'Original account',
    vendor: 'openai-codex',
    protocol: 'open-responses',
    base_url: 'https://api.openai.com/v1',
    proxy_mode: 'none',
    channel: 'codex',
    vendor_options: {},
    configured_credential_fields: [],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const bindGate = Promise.withResolvers<void>()
  let saved = provider
  let writes = 0
  let binds = 0
  let authorizations = 0
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([saved]) } }))
  await page.route('**/api/v1/providers/partial-provider/oauth', async (route) => {
    expect(route.request().method()).toBe('PATCH')
    const { session_id, input } = route.request().postDataJSON()
    writes += 1
    saved = { ...provider, ...input, base_url: 'https://normalized.example/v1' }
    binds += 1
    await bindGate.promise
    await route.fulfill({
      json: { data: { provider: saved, provider_id: saved.id, session_id, commit_state: 'partial' } },
    })
  })
  await page.route('**/api/v1/oauth/sessions/init', async (route) => {
    authorizations += 1
    await route.fallback()
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', (route) =>
    route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } }),
  )

  await page.goto('/providers/partial-provider?view=connection')
  const name = page.getByLabel('Connection name', { exact: true })
  const baseUrl = page.getByLabel('Base URL', { exact: true })
  await name.fill('Updated account')
  await baseUrl.fill('https://draft.example/v1')
  const popupPromise = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in again' }).click()
  await (await popupPromise).close()
  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
  expect(writes).toBe(0)
  expect(binds).toBe(0)
  await page.getByRole('button', { name: 'Save connection', exact: true }).click()
  try {
    await expect.poll(() => binds).toBe(1)
    await expect(name).toBeDisabled()
    await expect(baseUrl).toBeDisabled()
    await expect(page.getByRole('button', { name: 'Use another account' })).toBeDisabled()
    await page.getByRole('link', { name: 'Upstream models', exact: true }).click()
    await expect(page).toHaveURL('/admin/providers/partial-provider?view=connection')
    await expect(page.getByRole('button', { name: 'Save connection' })).toBeDisabled()
    expect(writes).toBe(1)
    expect(authorizations).toBe(1)

    bindGate.resolve()
    await expect(
      page.getByText(/Connection settings were saved, but the authorization could not be attached/),
    ).toBeVisible()
    await expect(name).toBeDisabled()
    await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
    await expect(name).toHaveValue('Updated account')
    await expect(baseUrl).toHaveValue('https://draft.example/v1')
    expect(saved.name).toBe('Updated account')
    expect(writes).toBe(1)
    expect(binds).toBe(1)
    await page.getByRole('link', { name: 'Upstream models', exact: true }).click()
    await expect(page).toHaveURL('/admin/providers/partial-provider?view=models')
  } finally {
    bindGate.resolve()
  }
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`Antigravity picker uses the registered personal and Ultra channels (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    const descriptor = {
      provider_id: 'antigravity',
      display_name: 'Antigravity',
      plugin: { id: 'antigravity', name: 'Antigravity' },
      channels: [
        { id: 'oauth', name: { 'en-US': 'Antigravity OAuth' } },
        { id: 'google-ai-ultra', name: { 'en-US': 'Google AI Ultra (OpenCode)' } },
      ].map((channel) => ({ ...channel, auth: { flow: 'authorization_code' }, capabilities: ['infer', 'auth_oauth'] })),
      config_groups: [],
      config_fields: [],
      capabilities: ['infer'],
      network: { extra_origins: [], field_origins: [] },
    }
    await page.route('**/api/v1/vendors*', (route) => route.fulfill({ json: { data: routePage([descriptor]) } }))
    await page.goto('/providers')
    await page.getByRole('button', { name: locale === 'en-US' ? /Add (your first )?provider/ : /添加.*供应商/ }).click()
    const grid = page.locator('[data-provider-grid]')
    await expect(grid.getByRole('button')).toHaveCount(2)
    await expect(grid).toContainText('Antigravity OAuth')
    await expect(grid).toContainText('Google AI Ultra')
    await expect(grid).toContainText(locale === 'en-US' ? 'OAuth account' : 'OAuth 账号')
    await page.locator('[data-provider-toolbar] input').fill(locale === 'en-US' ? 'Business' : '企业版')
    await expect(page.getByText(locale === 'en-US' ? 'No matching providers' : '没有匹配的供应商')).toBeVisible()
  })
}

for (const mode of ['create', 'reconnect'] as const) {
  const channel = 'oauth'
  test(`Antigravity ACP generation retains OAuth through ${mode} and save (${channel})`, async ({ page }) => {
    const baseUrl = 'https://antigravity.fixture.invalid'
    const channelName = 'Antigravity OAuth'
    const sessionId = 'antigravity-oauth-session'
    const fields = [
      ['acp_workspace_dir', 'Workspace directory', '/work/fixture'],
      ['acp_app_data_dir', 'Application data directory', '/data/fixture'],
      ['acp_append_prompt', 'Append instructions', 'Read the current workspace before editing.'],
      ['acp_system_prompt_ack', 'Acknowledgment', 'Understood.'],
    ] as const
    const generated = Object.fromEntries(fields.map(([key, , value]) => [key, value]))
    const descriptor = {
      provider_id: 'antigravity',
      catalog_id: null,
      display_name: 'Antigravity',
      description: null,
      plugin: { id: 'antigravity', name: 'Antigravity' },
      channels: [
        {
          id: channel,
          name: { 'en-US': channelName },
          description: { 'en-US': 'OAuth account' },
          auth: { flow: 'authorization_code' },
          protocol: 'google-gemini',
          default_base_url: baseUrl,
          capabilities: ['infer', 'auth_oauth', 'config_validation'],
          model_capabilities: [],
        },
      ],
      capabilities: ['infer', 'auth_oauth', 'config_validation'],
      config_fields: fields.map(([key, label]) => ({
        key,
        label: { 'en-US': label },
        kind: { type: 'string', multiline: key === 'acp_append_prompt' },
        group: 'acp_prompt',
        required: false,
        secret: false,
      })),
      config_groups: [
        {
          id: 'acp_prompt',
          label: { 'en-US': 'ACP system prompt configuration' },
          generator: { label: { 'en-US': 'Generate unique config' } },
        },
      ],
      network: { base_url_field: null, extra_origins: [], field_origins: [] },
      data_compat: {
        config_fields_format: 1,
        private_state_format: 1,
        credentials_format: 1,
        model_metadata_format: 1,
      },
    } satisfies ProviderMetadata
    const provider = {
      id: 'antigravity-provider',
      name: 'Antigravity',
      vendor: 'antigravity',
      channel,
      protocol: 'google-gemini',
      base_url: baseUrl,
      proxy_mode: 'none',
      vendor_options: {},
      configured_credential_fields: [],
      is_enabled: true,
      created_at: '2026-01-01T00:00:00Z',
      updated_at: '2026-01-01T00:00:00Z',
    }
    let saved = provider
    let createInput: unknown
    let updateInput: unknown
    let bindInput: unknown
    let cancelled = false
    await page.route('**/api/v1/vendors*', (route) => route.fulfill({ json: { data: routePage([descriptor]) } }))
    const taskRoute = { id: 'task', model_id: 'task-model', display_name: 'Task' }
    await page.route('**/api/v1/platform-llm', (route) =>
      route.fulfill({
        json: {
          data: {
            revision: 1,
            status: 'available',
            route_id: taskRoute.id,
            route: taskRoute,
            eligible_routes: [taskRoute],
          },
        },
      }),
    )
    await page.route('**/api/v1/platform-llm/provider-config-group', (route) =>
      route.fulfill({ json: { data: { values: generated } } }),
    )
    await page.route('**/api/v1/oauth/sessions/init', (route) =>
      route.fulfill({
        json: { data: { session_id: sessionId, vendor_id: 'antigravity', channel, flow: 'authorization_code' } },
      }),
    )
    await page.route(`**/api/v1/oauth/sessions/${sessionId}/status`, (route) =>
      route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } }),
    )
    await page.route(`**/api/v1/oauth/sessions/${sessionId}/cancel`, (route) => {
      cancelled = true
      return route.fulfill({ json: { data: null } })
    })
    await page.route('**/api/v1/providers/actions/create-oauth', (route) => {
      createInput = route.request().postDataJSON()
      return route.fulfill({
        json: {
          data: {
            commit_state: 'committed',
            session_id: route.request().postDataJSON().session_id,
            provider_id: provider.id,
            provider: provider,
          },
        },
      })
    })
    await page.route('**/api/v1/providers', (route) =>
      route.fulfill({ json: { data: routePage(mode === 'reconnect' || createInput ? [saved] : []) } }),
    )
    await page.route(`**/api/v1/providers/${provider.id}/oauth`, (route) => {
      const { session_id, input } = route.request().postDataJSON()
      updateInput = input
      bindInput = { session_id }
      saved = { ...saved, ...input }
      return route.fulfill({
        json: { data: { provider: saved, provider_id: saved.id, session_id, commit_state: 'committed' } },
      })
    })

    if (mode === 'create') {
      await page.goto('/providers')
      await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
      await page.getByRole('button', { name: /Antigravity.*OAuth account/ }).click()
    } else {
      await page.goto(`/providers/${provider.id}?view=connection`)
    }
    const authorized = page.getByText('Authorization complete', { exact: true })
    await page.getByRole('button', { name: 'Get sign-in link', exact: true }).click()
    await expect(authorized).toBeVisible()
    await page.getByRole('button', { name: 'Generate unique config', exact: true }).click()
    for (const [, label, value] of fields) await expect(page.getByLabel(label, { exact: true })).toHaveValue(value)
    await expect(authorized).toBeVisible()
    await page.getByLabel('Acknowledgment', { exact: true }).fill('Confirmed.')
    await expect(authorized).toBeVisible()

    const options = { ...generated, acp_system_prompt_ack: 'Confirmed.' }
    if (mode === 'create') {
      await page.getByRole('button', { name: 'Connect', exact: true }).click()
      await expect.poll(() => createInput).toMatchObject({ session_id: sessionId, input: { vendor_options: options } })
      await expect(page).toHaveURL(`/admin/providers/${provider.id}?view=connection`)
    } else {
      await page.getByRole('button', { name: 'Save connection', exact: true }).click()
      await expect.poll(() => updateInput).toMatchObject({ vendor_options: options })
      await expect.poll(() => bindInput).toEqual({ session_id: sessionId })
      await expect(page.locator('[data-sonner-toast]').getByText('Connection settings saved')).toBeVisible()
    }
    expect(cancelled).toBe(false)
  })
}

test('Provider Model specifications preserve direction, precision, and unknown states without per-row requests', async ({
  page,
}) => {
  const provider = {
    id: 'specification-provider',
    name: 'Specification Provider',
    vendor: 'openai-compatible',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://specification.example/v1',
    proxy_mode: 'none',
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const summary = {
    id: 'precision-model',
    name: 'Precision Model',
    available: true,
    source_kind: 'discovered',
    snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
    selection_policy: 'auto',
    specification: {
      limit: { context: 1050000 },
      modalities: { input: ['image', 'pdf'], output: ['text'] },
      reasoning_efforts: ['low', 'high'],
    },
    revision: 1,
  }
  const unknownSummary = {
    id: 'unknown-model',
    name: 'Unknown Model',
    available: true,
    source_kind: 'manual',
    snapshot_state: { type: 'edited', source: null },
    selection_policy: 'auto',
    specification: { limit: null, modalities: null },
    revision: 1,
  }
  let detailRequests = 0

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const path = url.pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    if (path === `/providers/${provider.id}/models` && request.method() === 'GET') {
      await route.fulfill({
        json: {
          data: {
            ...routePage([
              summary,
              unknownSummary,
              {
                ...summary,
                id: 'binary-limit',
                name: 'Binary Limit',
                specification: { ...summary.specification, limit: { context: 1048576 } },
              },
            ]),
          },
        },
      })
      return
    }
    if (path === `/providers/${provider.id}/model` && request.method() === 'GET') {
      detailRequests += 1
      await route.fulfill({
        json: {
          data: {
            ...summary,
            metadata: {
              id: summary.id,
              name: summary.name,
              limit: summary.specification.limit,
              modalities: summary.specification.modalities,
              reasoning_efforts: summary.specification.reasoning_efforts,
            },
            extensions: {},
            created_at: '2026-01-01T00:00:00Z',
            updated_at: '2026-01-01T00:00:00Z',
          },
        },
      })
      return
    }
    await route.fallback()
  })

  await page.goto(`/providers/${provider.id}?view=models`)
  const table = page.getByRole('table', { name: 'Models from this provider' })
  const precisionRow = table.getByRole('row').filter({ hasText: /Precision Model.*precision-model/ })
  const unknownRow = table.getByRole('row').filter({ hasText: /Unknown Model.*unknown-model/ })
  const binaryRow = table.getByRole('row').filter({ hasText: /Binary Limit.*binary-limit/ })
  await expect(binaryRow.getByRole('button', { name: 'Context tokens binary-limit', exact: true })).toHaveText('1M')
  const identityCell = precisionRow.getByRole('cell').filter({ hasText: /Precision Model.*precision-model/ })
  await expect(identityCell).not.toContainText('1.05M')
  await expect(identityCell).not.toContainText('Input')
  await expect(precisionRow.getByRole('button', { name: 'Context tokens precision-model', exact: true })).toHaveText(
    '1.05M',
  )
  await expect(precisionRow.getByRole('button', { name: 'Reasoning effort precision-model', exact: true })).toHaveText(
    'low, high',
  )
  const precisionModalities = precisionRow.getByRole('button', { name: 'Modalities precision-model', exact: true })
  const precisionInput = precisionModalities.getByRole('group', { name: 'Input', exact: true })
  const precisionOutput = precisionModalities.getByRole('group', { name: 'Output', exact: true })
  await expect(precisionInput.getByRole('listitem')).toHaveText(['Image', 'PDF'])
  await expect(precisionOutput.getByRole('listitem')).toHaveText(['Text'])
  const unknownModalities = unknownRow.getByRole('button', { name: 'Modalities unknown-model', exact: true })
  await expect(unknownModalities.getByRole('group', { name: 'Input', exact: true })).toContainText('Not registered')
  await expect(unknownModalities.getByRole('group', { name: 'Output', exact: true })).toContainText('Not registered')
  await expect(unknownRow.getByRole('button', { name: 'Context tokens unknown-model', exact: true })).toHaveText(
    'Not registered',
  )
  await expect(unknownRow.getByRole('button', { name: 'Reasoning effort unknown-model', exact: true })).toHaveText(
    'Not registered',
  )
  await expect.poll(() => detailRequests).toBe(0)
})

test('Model specification filters combine all conditions and compose with catalog filters', async ({ page }) => {
  const provider = {
    id: 'filter-provider',
    name: 'Filter Provider',
    vendor: 'openai-compatible',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://filter.example/v1',
    proxy_mode: 'none',
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const matchingSpecification = {
    limit: { context: 128000 },
    modalities: { input: ['text', 'image', 'pdf'], output: ['text', 'audio'] },
    reasoning_efforts: ['low', 'high'],
  }
  const model = (
    id: string,
    name: string,
    specification:
      | typeof matchingSpecification
      | {
          limit: { context: number | null } | null
          modalities: { input: string[]; output: string[] } | null
          reasoning_efforts?: string[]
        },
    overrides: Partial<{ available: boolean; source_kind: 'discovered' | 'manual' }> = {},
  ) => ({
    id,
    name,
    available: overrides.available ?? true,
    source_kind: overrides.source_kind ?? 'discovered',
    snapshot_state:
      overrides.source_kind === 'manual'
        ? { type: 'edited', source: null }
        : { type: 'imported', source: { type: 'discovery' }, pinned: [] },
    selection_policy: 'auto',
    specification,
    revision: 1,
  })
  const models = [
    model('exact-match', 'Exact Match', matchingSpecification, { source_kind: 'manual' }),
    model('below-boundary', 'Below Boundary', {
      ...matchingSpecification,
      limit: { ...matchingSpecification.limit, context: 127999 },
    }),
    model('above-boundary', 'Above Boundary', {
      ...matchingSpecification,
      limit: { ...matchingSpecification.limit, context: 128001 },
    }),
    model('missing-input', 'Missing Input', {
      ...matchingSpecification,
      modalities: { input: ['text', 'image'], output: ['text', 'audio', 'pdf'] },
    }),
    model('missing-output', 'Missing Output', {
      ...matchingSpecification,
      modalities: { input: ['text', 'image', 'pdf', 'audio'], output: ['text'] },
    }),
    model('missing-effort', 'Missing Effort', { ...matchingSpecification, reasoning_efforts: ['low'] }),
    model('unknown-values', 'Unknown Values', { limit: null, modalities: null }),
    model('source-decoy', 'Exact Match Synced', matchingSpecification),
    model('usage-decoy', 'Exact Match Unused', matchingSpecification, { source_kind: 'manual' }),
    model('status-decoy', 'Exact Match Retired', matchingSpecification, { available: false, source_kind: 'manual' }),
  ]
  const referencedRoute = {
    id: 'filter-route',
    model_id: 'filter-route',
    display_name: null,
    balance: 'priority',
    target_provider: provider.id,
    target_model: 'exact-match',
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    targets: [
      {
        id: 'filter-target',
        model_id: 'filter-route',
        backend_kind: 'provider',
        provider_id: provider.id,
        model: 'exact-match',
        enabled: true,
        priority: 1,
        created_at: '2026-01-01T00:00:00Z',
      },
    ],
  }
  let detailRequests = 0

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    if (path === `/providers/${provider.id}/models` && request.method() === 'GET') {
      await route.fulfill({ json: { data: { ...routePage(models) } } })
      return
    }
    if (path === `/providers/${provider.id}/model` && request.method() === 'GET') detailRequests += 1
    await route.fallback()
  })
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([referencedRoute]) } }))

  await page.goto(`/providers/${provider.id}?view=models`)
  const table = page.getByRole('table', { name: 'Models from this provider' })
  const filterButton = table.getByRole('button', { name: 'Show filter menu for Model specification' })
  await filterButton.click()
  const specificationDialog = page.getByRole('dialog', { name: 'Filter by Model specification' })
  await expect(specificationDialog).toContainText('Match all selected conditions')

  await specificationDialog.getByRole('spinbutton', { name: 'Minimum context tokens' }).fill('128000')
  await expect(table.getByRole('row').filter({ hasText: 'Unknown Values' })).toBeVisible()
  await page.keyboard.press('Escape')
  await filterButton.click()
  await expect(specificationDialog.getByRole('spinbutton', { name: 'Minimum context tokens' })).toHaveValue('')

  await specificationDialog.getByRole('combobox', { name: 'Context preset' }).click()
  await page.getByRole('option', { name: '128K', exact: true }).click()
  const inputGroup = specificationDialog.getByRole('group', { name: 'Input modalities' })
  await inputGroup.getByRole('checkbox', { name: 'Image', exact: true }).check()
  await inputGroup.getByRole('checkbox', { name: 'PDF', exact: true }).check()
  const outputGroup = specificationDialog.getByRole('group', { name: 'Output modalities' })
  await outputGroup.getByRole('checkbox', { name: 'Text', exact: true }).check()
  await outputGroup.getByRole('checkbox', { name: 'Audio', exact: true }).check()
  await specificationDialog.getByRole('checkbox', { name: 'high', exact: true }).check()
  await specificationDialog.getByRole('button', { name: 'Apply', exact: true }).click()
  await expect(specificationDialog).toBeHidden()

  await expect(table.getByRole('row').filter({ hasText: 'Exact Match' })).toHaveCount(3)
  await expect(table.getByRole('row').filter({ hasText: 'Below Boundary' })).toHaveCount(0)
  await expect(table.getByRole('row').filter({ hasText: 'Above Boundary' })).toBeVisible()
  await expect(table.getByRole('row').filter({ hasText: 'Missing Input' })).toHaveCount(0)
  await expect(table.getByRole('row').filter({ hasText: 'Missing Output' })).toHaveCount(0)
  await expect(table.getByRole('row').filter({ hasText: 'Missing Effort' })).toHaveCount(0)
  await expect(table.getByRole('row').filter({ hasText: 'Unknown Values' })).toHaveCount(0)

  await filterButton.click()
  await specificationDialog.getByRole('spinbutton', { name: 'Minimum context tokens' }).fill('1000000')
  await inputGroup.getByRole('checkbox', { name: 'PDF', exact: true }).uncheck()
  await page.keyboard.press('Escape')
  await expect(table.getByRole('row').filter({ hasText: /Exact Match.*exact-match/ })).toBeVisible()

  await filterButton.click()
  await expect(specificationDialog.getByRole('spinbutton', { name: 'Minimum context tokens' })).toHaveValue('128000')
  await expect(inputGroup.getByRole('checkbox', { name: 'PDF', exact: true })).toBeChecked()
  await specificationDialog.getByRole('combobox', { name: 'Context preset' }).click()
  await page.getByRole('option', { name: 'Custom', exact: true }).click()
  await specificationDialog.getByRole('spinbutton', { name: 'Minimum context tokens' }).fill('128000')
  await specificationDialog.getByRole('button', { name: 'Apply', exact: true }).click()
  await expect(table.getByRole('row').filter({ hasText: 'Exact Match' })).toHaveCount(3)
  await expect(table.getByRole('row').filter({ hasText: 'Below Boundary' })).toHaveCount(0)
  await expect(table.getByRole('row').filter({ hasText: 'Above Boundary' })).toBeVisible()
  await expect(table.getByRole('row').filter({ hasText: 'Unknown Values' })).toHaveCount(0)

  await page.locator('#provider-model-search-desktop').fill('Exact Match')
  await page.getByRole('button', { name: 'Show filter menu for Status' }).click()
  const availabilityDialog = page.getByRole('dialog', { name: 'Filter by Status' })
  await availabilityDialog.locator('[data-slot="select-trigger"][aria-label="Status"]').click()
  await page.getByRole('option', { name: 'Available', exact: true }).click()
  await availabilityDialog.getByRole('button', { name: 'Apply' }).click()
  await page.getByRole('button', { name: 'Show filter menu for Source' }).click()
  const sourceDialog = page.getByRole('dialog', { name: 'Filter by Source' })
  await sourceDialog.locator('[data-slot="select-trigger"][aria-label="Source"]').click()
  await page.getByRole('option', { name: 'Added manually', exact: true }).click()
  await sourceDialog.getByRole('button', { name: 'Apply' }).click()
  await page.getByRole('button', { name: 'Show filter menu for Usage' }).click()
  const usageDialog = page.getByRole('dialog', { name: 'Filter by Usage' })
  await usageDialog.locator('[data-slot="select-trigger"][aria-label="Usage"]').click()
  await page.getByRole('option', { name: 'In use', exact: true }).click()
  await usageDialog.getByRole('button', { name: 'Apply' }).click()
  await expect(table.getByRole('row').filter({ hasText: /Exact Match.*exact-match/ })).toHaveCount(1)
  await expect(table.getByRole('row').filter({ hasText: 'Exact Match Synced' })).toHaveCount(0)
  await expect(table.getByRole('row').filter({ hasText: 'Exact Match Unused' })).toHaveCount(0)
  await expect(table.getByRole('row').filter({ hasText: 'Exact Match Retired' })).toHaveCount(0)

  await filterButton.click()
  await specificationDialog.getByRole('spinbutton', { name: 'Minimum context tokens' }).fill('128001')
  await specificationDialog.getByRole('button', { name: 'Apply', exact: true }).click()
  await expect(table).toContainText('No models match these filters.')
  await filterButton.click()
  await specificationDialog.getByRole('button', { name: 'Clear', exact: true }).click()
  await expect(specificationDialog).toBeHidden()
  await expect(table.getByRole('row').filter({ hasText: /Exact Match.*exact-match/ })).toHaveCount(1)
  await expect(table.getByRole('row').filter({ hasText: 'Unknown Values' })).toHaveCount(0)
  await page.locator('#provider-model-search-desktop').fill('__no_match__')
  await expect(table).toContainText('No models match these filters.')
  await table.getByRole('button', { name: 'Clear filters', exact: true }).click()
  await expect(table.getByRole('row').filter({ hasText: 'Unknown Values' })).toBeVisible()

  await page.setViewportSize({ width: 390, height: 844 })
  const mobileList = page.locator('.route-mobile-list')
  await mobileList.getByRole('button', { name: 'Filter models', exact: true }).click()
  const mobileFilters = page.getByRole('dialog', { name: 'Filter models', exact: true })
  await mobileFilters.getByRole('spinbutton', { name: 'Minimum context tokens' }).fill('128000')
  await mobileFilters.getByRole('button', { name: 'Show models', exact: true }).click()
  await expect(mobileList).not.toContainText('Unknown Values')
  await expect(mobileList).not.toContainText('Below Boundary')
  await expect(mobileList).toContainText('Exact Match')
  await mobileList.getByRole('button', { name: 'Clear filters', exact: true }).click()
  await expect(mobileList).toContainText('Unknown Values')
  await expect.poll(() => detailRequests).toBe(0)
})

test('Provider Model editor uses structured fields and preserves exact decimal input', async ({ page }) => {
  const provider = {
    id: 'visual-provider',
    name: 'Visual Provider',
    vendor: 'openai',
    protocol: 'openai-compatible',
    base_url: 'https://models.example/v1',
    proxy_mode: 'none',
    channel: 'default',
    vendor_options: {},
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const summary = {
    id: 'gpt-test',
    name: 'GPT Test',
    available: true,
    source_kind: 'discovered',
    snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
    selection_policy: 'auto',
    specification: { limit: { context: 128000 }, modalities: null },
    revision: 1,
  }
  const unavailableSummary = { ...summary, id: 'gpt-retired', name: 'GPT Retired', available: false }
  const detail = {
    ...summary,
    metadata: {
      id: 'gpt-test',
      name: 'GPT Test',
      description: 'Structured metadata',
      family: 'gpt',
      knowledge: '2025-01',
      release_date: '2026-01-01',
      last_updated: '2026-02-01',
      open_weights: true,
      modalities: { input: ['text', 'image', 'binary'], output: ['text'] },
      limit: { context: 128000 },
      cost: {
        input: 0.25,
        output: 1,
        cache_read: 0.025,
        cache_write: 0.5,
        context_over_200k: { input: 5, output: 22.5 },
        tiers: [{ tier: { type: 'context', size: 272000 }, input: 6, output: 24, cache_read: 0.6, cache_write: 12 }],
      },
      reasoning_efforts: ['low', 'medium', 'high', 'future'],
      vendor_extension: { mode: 'private' },
    },
    extensions: { vendor_extension: { mode: 'private' } },
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  let updateBody = ''
  const prepareBodies: Array<{ model_id: string; template_id?: string }> = []

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const path = url.pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    if (path === '/providers/visual-provider/models' && request.method() === 'GET') {
      await route.fulfill({ json: { data: { ...routePage([unavailableSummary, summary]) } } })
      return
    }
    if (
      path === '/providers/visual-provider/model' &&
      url.searchParams.get('model_id') === 'gpt-test' &&
      request.method() === 'GET'
    ) {
      await route.fulfill({ json: { data: detail } })
      return
    }
    if (path === '/providers/visual-provider/model' && request.method() === 'PATCH') {
      updateBody = request.postData() ?? ''
      await route.fulfill({ json: { data: { ...detail, revision: 2 } } })
      return
    }
    if (path === '/providers/visual-provider/model/prepare' && request.method() === 'POST') {
      const body = request.postDataJSON() as { model_id: string; template_id?: string }
      prepareBodies.push(body)
      if (body.template_id === 'anthropic/claude-opus-4.6') {
        await route.fulfill({
          status: 404,
          json: { code: 'CATALOG_MODEL_NOT_FOUND', error: 'Selected model is no longer available.' },
        })
        return
      }
      await route.fulfill({
        json: {
          data: {
            id: body.model_id,
            snapshot_state: body.template_id
              ? { type: 'imported', source: { type: 'canonical', model_id: body.template_id }, pinned: [] }
              : { type: 'unregistered' },
            available: true,
            source_kind: 'manual',
            selection_policy: 'auto',
            metadata: {
              id: body.model_id,
              name: body.template_id ? 'GPT-5.4' : 'Known New Model',
              reasoning_efforts: ['high'],
            },
            extensions: body.template_id ? { benchmarks: [{ name: 'Template benchmark' }] } : {},
            revision: 1,
            created_at: '',
            updated_at: '',
          },
        },
      })
      return
    }
    await route.fallback()
  })

  await page.goto('/providers/visual-provider?view=models')
  const availableModelRow = page.getByRole('row').filter({ hasText: /GPT Test.*gpt-test/ })
  await expect(availableModelRow).toBeVisible()
  await expect(page.getByRole('row').filter({ hasText: /GPT Retired.*gpt-retired/ })).toHaveCount(0)
  await expect(page.getByRole('link', { name: 'Edit' })).toHaveCount(0)
  await expect(page.getByText('Shown when adding models', { exact: true })).toHaveCount(0)
  await availableModelRow
    .getByRole('cell')
    .filter({ hasText: /GPT Test.*gpt-test/ })
    .click()

  // 编辑器替换模型清单后，模型 ID 只出现在编辑器页头：桌面表格与移动列表也在 DOM 中，需限定可见表面。
  const modelEditor = page.locator('section[aria-labelledby="provider-model-editor-title"]')
  await expect(modelEditor.getByRole('heading', { name: 'GPT Test', exact: true })).toBeVisible()
  await expect(modelEditor.getByRole('button', { name: 'gpt-test', exact: true })).toBeVisible()
  const extensionFields = page.getByRole('button', { name: 'Other details · 1', exact: true })
  await expect(extensionFields).toHaveAttribute('aria-expanded', 'false')
  await extensionFields.click()
  await expect(extensionFields).toHaveAttribute('aria-expanded', 'true')
  const extensionPreview = extensionFields.locator('..').locator('pre')
  await expect(extensionPreview).toContainText('"vendor_extension"')
  await expect(extensionPreview).toContainText('"private"')
  await expect(page.locator('#provider-model-cost-tier-0')).toHaveValue('272000')
  const inputModalities = page.locator('[data-modality-select="input"]')
  await expect(inputModalities.getByRole('listitem')).toHaveText(['Text', 'Image', 'binary'])
  await inputModalities.click()
  for (const value of ['Text', 'Image', 'Audio', 'Video', 'PDF', 'binary']) {
    await expect(page.getByRole('option', { name: value, exact: true })).toBeVisible()
  }
  await page.getByRole('option', { name: 'Audio', exact: true }).click()
  await page.keyboard.press('Escape')

  const outputModalities = page.locator('[data-modality-select="output"]')
  await expect(outputModalities.getByRole('listitem')).toHaveText(['Text'])
  await outputModalities.click()
  for (const value of ['Text', 'Image', 'Audio', 'Video', 'PDF']) {
    await expect(page.getByRole('option', { name: value, exact: true })).toBeVisible()
  }
  await page.getByRole('option', { name: 'Image', exact: true }).click()
  await page.keyboard.press('Escape')
  const effortValuesSelect = page.locator('[data-effort-values-select]')
  await expect(effortValuesSelect).toContainText('low, medium, high, future')
  await effortValuesSelect.click()
  for (const value of ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'future']) {
    await expect(page.getByRole('option', { name: value, exact: true })).toBeVisible()
  }
  await page.getByRole('option', { name: 'none', exact: true }).click()
  await page.getByRole('combobox', { name: 'Search or enter a custom effort', exact: true }).fill('custom-effort')
  await page.getByRole('option', { name: 'Add "custom-effort"', exact: true }).click()
  await page.keyboard.press('Escape')
  await expect(effortValuesSelect).toContainText('none, low, medium, high, future, custom-effort')
  await page.locator('#provider-model-cost-input').fill('0.123456789012345678')
  await expect(page.locator('#provider-model-cost-input')).toHaveValue('0.123456789012345678')
  await page.getByRole('button', { name: 'Save model' }).click()

  await expect.poll(() => updateBody).toContain('0.123456789012345678')
  const savedChanges = JSON.parse(updateBody).changes
  expect(savedChanges).toEqual({
    'modalities.input': ['text', 'image', 'audio', 'binary'],
    'modalities.output': ['text', 'image'],
    reasoning_efforts: ['none', 'low', 'medium', 'high', 'future', 'custom-effort'],
    'cost.input': { amount: '0.123456789012345678', currency: 'usd' },
  })

  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await page.getByRole('button', { name: 'Add manually', exact: true }).click()
  const manualModelPicker = page.getByRole('combobox', { name: 'Search model template' })
  await manualModelPicker.fill('openai/gpt-5.4')
  await page.getByRole('option', { name: /GPT-5\.4.*openai\/gpt-5\.4/ }).click()
  await expect(manualModelPicker).toHaveValue('GPT-5.4')
  await page.getByRole('button', { name: 'Clear selected model' }).click()
  await expect(page.getByRole('button', { name: 'Continue' })).toBeDisabled()
  await manualModelPicker.fill('openai/gpt-5.4')
  await page.getByRole('option', { name: /GPT-5\.4.*openai\/gpt-5\.4/ }).click()
  await page.getByRole('button', { name: 'Continue' }).click()
  await expect.poll(() => prepareBodies[0]).toEqual({ model_id: 'gpt-5.4', template_id: 'openai/gpt-5.4' })
  await expect(page.getByRole('dialog').getByText('gpt-5.4', { exact: true })).toBeVisible()
  await expect(page.locator('#provider-model-name')).toHaveValue('GPT-5.4')
  await expect(extensionFields).toHaveAttribute('aria-expanded', 'false')
  await extensionFields.click()
  await expect(extensionFields).toHaveAttribute('aria-expanded', 'true')
  await expect(extensionPreview).toContainText('"benchmarks"')
  await expect(extensionPreview).toContainText('Template benchmark')

  await page.getByRole('button', { name: 'Close model editor' }).click()
  await page.getByRole('button', { name: 'Add manually', exact: true }).click()
  await manualModelPicker.fill('openai/gpt-5.3-codex-spark')
  await page.getByRole('option', { name: /GPT-5\.3 Codex Spark.*openai\/gpt-5\.3-codex-spark/ }).click()
  const [manualDialogBounds, manualPickerBounds] = await Promise.all([
    page.getByRole('dialog', { name: 'Add a model manually' }).boundingBox(),
    manualModelPicker.boundingBox(),
  ])
  if (!manualDialogBounds || !manualPickerBounds) {
    throw new Error('Add-model picker is not visible')
  }
  expect(manualPickerBounds.x + manualPickerBounds.width).toBeLessThanOrEqual(
    manualDialogBounds.x + manualDialogBounds.width,
  )
  await page.getByRole('button', { name: 'Clear selected model' }).click()
  await manualModelPicker.fill('anthropic/claude-opus-4.6')
  await page.getByRole('option', { name: /Claude Opus 4\.6.*anthropic\/claude-opus-4\.6/ }).click()
  await page.getByRole('button', { name: 'Continue' }).click()
  await expect(page.getByText('The selected model is no longer available. Search for another model.')).toBeVisible()
  await expect(page.getByRole('dialog', { name: 'Add a model manually' })).toBeVisible()
  await expect(manualModelPicker).toHaveValue('Claude Opus 4.6')
})

test('OAuth Provider can copy and open the pending authorization URL without restarting sign-in', async ({
  context,
  page,
}) => {
  const authUrl = 'https://oauth.example.test/authorize?state=fixture%2Bstate&redirect_uri=http%3A%2F%2Flocalhost'
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  await context.route('https://oauth.example.test/**', (route) => route.fulfill({ body: 'Fixture sign-in page' }))
  let authorizations = 0
  await page.route('**/api/v1/oauth/sessions/init', (route) => {
    authorizations += 1
    return route.fulfill({
      json: {
        data: {
          session_id: 'oauth-session-1',
          vendor_id: 'openai-codex',
          channel: 'codex',
          flow: 'authorization_code',
          callback_mode: 'auto',
          expires_in: 600,
          interval: 2,
        },
      },
    })
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', (route) =>
    route.fulfill({ json: { data: { status: 'pending', auth_url: authUrl, expires_in: 600 } } }),
  )
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/cancel', (route) =>
    route.fulfill({ json: { data: null } }),
  )

  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /Codex.*OAuth account/ }).click()
  await page.getByRole('button', { name: 'Get sign-in link' }).click()
  const copy = page.getByRole('button', { name: 'Copy sign-in link' })
  await copy.click()
  await expect(page.locator('[data-sonner-toast]')).toContainText('Copied to clipboard.')
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(authUrl)
  expect(context.pages()).toEqual([page])

  const popupPromise = context.waitForEvent('page')
  await page.getByRole('button', { name: 'Open sign-in page' }).click()
  const popup = await popupPromise
  await expect(popup).toHaveURL(authUrl)
  await popup.close()
  expect(authorizations).toBe(1)

  await page.getByRole('button', { name: 'Cancel sign-in' }).click()
  await expect(copy).toHaveCount(0)
})

test('OAuth Provider copies the full sign-in URL without the Clipboard API', async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', { value: undefined })
  })
  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /Codex.*OAuth account/ }).click()
  await page.getByRole('button', { name: 'Get sign-in link' }).click()
  await page.getByRole('button', { name: 'Copy sign-in link' }).click()
  await expect(page.locator('[data-sonner-toast]')).toContainText('Copied to clipboard.')
  const pasteTarget = page.getByLabel('Callback URL', { exact: true })
  await pasteTarget.press('ControlOrMeta+V')
  await expect(pasteTarget).toHaveValue('https://auth.openai.example/authorize')
})

test('OAuth Provider configuration allows manual completion while the localhost listener is active', async ({
  context,
  page,
}) => {
  const authUrl = 'https://auth.openai.example/authorize'
  await context.route(authUrl, (route) => route.fulfill({ body: 'Fixture sign-in page' }))
  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /Codex.*OAuth account/ }).click()

  await expect(page.getByLabel('Connection name')).toHaveValue('OpenAI Codex')

  const initRequest = page.waitForRequest(
    (request) => request.url().endsWith('/api/v1/oauth/sessions/init') && request.method() === 'POST',
  )
  const popupPromise = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in with OAuth' }).click()
  const popup = await popupPromise
  await expect(popup).toHaveURL(authUrl)
  await popup.close()

  expect((await initRequest).postDataJSON()).toMatchObject({
    vendor_id: 'openai-codex',
    channel: 'codex',
    proxy_mode: 'system',
    callback_mode: 'auto',
  })
  await expect(page.getByText('Waiting for authorization…')).toBeVisible()
  await expect(page.getByLabel('Callback URL')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Complete', exact: true })).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Open sign-in page' })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Cancel sign-in' })).toBeVisible()

  let createBody: Record<string, unknown> | undefined
  const createGate = Promise.withResolvers<void>()
  await page.route('**/api/v1/providers/actions/create-oauth', async (route) => {
    createBody = route.request().postDataJSON()
    await createGate.promise
    await route.fulfill({
      json: {
        data: {
          commit_state: 'committed',
          session_id: route.request().postDataJSON().session_id,
          provider_id: 'connected',
          provider: detailProvider('connected', {
            name: 'OpenAI Codex',
            vendor: 'openai-codex',
            channel: 'codex',
            protocol: 'open-responses',
            proxy_mode: 'system',
            configured_credential_fields: [],
            auth_mode: 'oauth',
          }),
        },
      },
    })
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/complete', async (route) => {
    await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', async (statusRoute) => {
      await statusRoute.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } })
    })
    await route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } })
  })
  const callbackUrl = 'http://localhost:1457/auth/callback?code=test-code&state=test-state'
  const completeRequest = page.waitForRequest(
    (request) =>
      request.url().endsWith('/api/v1/oauth/sessions/oauth-session-1/complete') && request.method() === 'POST',
  )
  await page.getByLabel('Callback URL').fill(callbackUrl)
  await page.getByRole('button', { name: 'Complete', exact: true }).click()
  expect((await completeRequest).postDataJSON()).toEqual({ input: { type: 'callback_url', value: callbackUrl } })
  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
  await expect(page.getByLabel('Callback URL')).toHaveCount(0)
  expect(createBody).toBeUndefined()
  await page.getByRole('button', { name: 'Connect', exact: true }).click()
  await expect.poll(() => createBody).toMatchObject({ session_id: 'oauth-session-1' })
  createGate.resolve()
})

test('OAuth refresh-token tab verifies a token, preserves input on error, and cancels active OAuth sessions', async ({
  page,
}) => {
  const cancelledSessions: string[] = []
  let createBody: Record<string, unknown> | undefined
  let rejectExchange = true
  await page.route('**/api/v1/oauth/sessions/*/cancel', async (route) => {
    const segments = new URL(route.request().url()).pathname.split('/')
    cancelledSessions.push(segments.at(-2) ?? '')
    await route.fulfill({ json: { data: null } })
  })
  await page.route('**/api/v1/oauth/sessions/refresh-token', async (route) => {
    if (rejectExchange) {
      await route.fulfill({
        status: 400,
        json: { error: JSON.stringify({ code: 'AUTH_EXCHANGE_REJECTED', message: 'invalid_grant' }) },
      })
      return
    }
    await route.fulfill({
      json: {
        data: {
          session_id: 'oauth-session-refresh-1',
          vendor_id: 'openai-codex',
          channel: 'codex',
          status: 'ready',
          expires_in: 600,
          resource_url: null,
        },
      },
    })
  })
  await page.route('**/api/v1/providers/actions/create-oauth', async (route) => {
    createBody = route.request().postDataJSON()
    await route.fulfill({
      json: {
        data: {
          commit_state: 'committed',
          session_id: route.request().postDataJSON().session_id,
          provider_id: 'connected',
          provider: detailProvider('connected', {
            name: 'OpenAI Codex',
            vendor: 'openai-codex',
            channel: 'codex',
            protocol: 'open-responses',
            proxy_mode: 'system',
            configured_credential_fields: [],
            auth_mode: 'oauth',
          }),
        },
      },
    })
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /Codex.*OAuth account/ }).click()

  await expect(page.getByRole('tab', { name: 'OAuth sign-in', exact: true })).toHaveAttribute('aria-selected', 'true')
  const refreshTab = page.getByRole('tab', { name: 'Refresh token', exact: true })
  await expect(refreshTab).toBeVisible()

  // Start an OAuth link first, then switch to Refresh token; the active OAuth session must cancel.
  await page.getByRole('button', { name: 'Get sign-in link', exact: true }).click()
  await expect(page.getByText('Waiting for authorization…')).toBeVisible()
  await refreshTab.click()
  await expect.poll(() => cancelledSessions).toContain('oauth-session-1')

  const tokenInput = page.getByRole('textbox', { name: 'Refresh token', exact: true })
  await tokenInput.fill('rt-invalid-token')
  // Pressing Enter verifies the token instead of submitting the outer provider form prematurely.
  await tokenInput.press('Enter')
  await expect(
    page.getByText('Authorization or refresh token was rejected. Check the token or sign in again.'),
  ).toBeVisible()
  await expect(tokenInput).toHaveValue('rt-invalid-token')
  expect(createBody).toBeUndefined()

  rejectExchange = false
  await tokenInput.fill('  rt-valid-token  ')
  const refreshRequest = page.waitForRequest(
    (request) => request.url().endsWith('/api/v1/oauth/sessions/refresh-token') && request.method() === 'POST',
  )
  await page.getByRole('button', { name: 'Verify & authorize', exact: true }).click()
  expect((await refreshRequest).postDataJSON()).toMatchObject({
    vendor_id: 'openai-codex',
    channel: 'codex',
    proxy_mode: 'system',
    refresh_token: 'rt-valid-token',
  })
  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
  expect(createBody).toBeUndefined()
  await page.getByRole('button', { name: 'Connect', exact: true }).click()
  await expect.poll(() => createBody).toMatchObject({ session_id: 'oauth-session-refresh-1' })
})

test('OAuth reauthorize dialog and connection view support refresh-token authorization', async ({ page }) => {
  const provider = {
    id: 'oauth-refresh-provider',
    name: 'Codex Refresh Account',
    vendor: 'openai-codex',
    protocol: 'open-responses',
    base_url: 'https://fixture.invalid/codex',
    proxy_mode: 'none',
    channel: 'codex',
    vendor_options: { mid_conversation_system: 'native' } as Record<string, string>,
    configured_credential_fields: [],
    credential_status: 'invalid',
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const cancelledSessions: string[] = []
  let bindBody: Record<string, unknown> | undefined
  let updateBody: Record<string, unknown> | undefined
  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    if (path === `/providers/${provider.id}/oauth/bind` && request.method() === 'POST') {
      bindBody = request.postDataJSON()
      provider.credential_status = 'ok'
      await route.fulfill({ json: { data: provider } })
      return
    }
    if (path === `/providers/${provider.id}/oauth` && request.method() === 'PATCH') {
      const { session_id, input } = request.postDataJSON()
      updateBody = input
      bindBody = { session_id }
      provider.credential_status = 'ok'
      await route.fulfill({
        json: { data: { provider, provider_id: provider.id, session_id, commit_state: 'committed' } },
      })
      return
    }
    await route.fallback()
  })
  await page.route('**/api/v1/oauth/sessions/*/cancel', async (route) => {
    const segments = new URL(route.request().url()).pathname.split('/')
    cancelledSessions.push(segments.at(-2) ?? '')
    await route.fulfill({ json: { data: null } })
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: `More actions for ${provider.name}` }).click()
  const popup = page.waitForEvent('popup')
  await page.getByRole('menuitem', { name: 'Reauthorize', exact: true }).click()
  await (await popup).close()

  const dialog = page.getByRole('dialog')
  await dialog.getByRole('tab', { name: 'Refresh token', exact: true }).click()
  await expect.poll(() => cancelledSessions).toContain('oauth-session-1')
  await dialog.getByRole('textbox', { name: 'Refresh token', exact: true }).fill('rt-reauth-token')
  const refresh = page.waitForRequest('**/api/v1/oauth/sessions/refresh-token')
  await dialog.getByRole('button', { name: 'Verify & authorize', exact: true }).click()
  const refreshRequest = await refresh
  expect(refreshRequest.method()).toBe('POST')
  expect(refreshRequest.postDataJSON()).toEqual({
    provider_id: provider.id,
    vendor_id: provider.vendor,
    channel: provider.channel,
    proxy_mode: provider.proxy_mode,
    protocol: provider.protocol,
    base_url: provider.base_url,
    options: {},
    credentials: {},
    refresh_token: 'rt-reauth-token',
  })
  await expect.poll(() => bindBody).toEqual({ session_id: 'oauth-session-refresh-1' })
  await expect(page.getByRole('dialog')).toHaveCount(0)

  provider.vendor_options = {}
  bindBody = undefined
  await page.goto(`/providers/${provider.id}?view=connection`)
  await page.getByRole('tab', { name: 'Refresh token', exact: true }).click()
  await page.getByRole('textbox', { name: 'Refresh token', exact: true }).fill('rt-reconnect-token')
  await page.getByRole('button', { name: 'Verify & authorize', exact: true }).click()
  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
  expect(updateBody).toBeUndefined()
  expect(bindBody).toBeUndefined()
  await page.getByRole('button', { name: 'Save connection', exact: true }).click()
  await expect.poll(() => updateBody).toMatchObject({ base_url: provider.base_url })
  await expect.poll(() => bindBody).toEqual({ session_id: 'oauth-session-refresh-1' })
  await expect(page.locator('[data-sonner-toast]')).toContainText('Connection settings saved')
})

for (const scenario of ['single', 'multiple', 'disabled', 'temporary'] as const) {
  test(`OAuth manual authorization handles organization license ${scenario}`, async ({ page }) => {
    const input = { type: 'text', label: { 'en-US': 'Authorization code or full callback URL' }, secret: true }
    const session = {
      session_id: 'choice-session',
      vendor_id: 'organization-fixture',
      channel: 'business',
      flow: 'authorization_code',
      callback_mode: 'manual',
      listener_state: 'not_required',
      redirect_uri: '',
      expires_in: 600,
      interval: 2,
      manual_input: input,
      auth_url: 'https://fixture.invalid/authorize',
    }
    const descriptor = {
      provider_id: 'organization-fixture',
      plugin: { id: 'organization-fixture', name: 'Organization Fixture' },
      display_name: 'Organization Fixture',
      description: 'Local OAuth fixture',
      channels: [
        {
          id: 'business',
          name: { 'en-US': 'Organization Fixture Business / Teams' },
          description: { 'en-US': 'Organization license' },
          auth: { flow: 'authorization_code', callback: null, manual_input: input },
          protocol: 'google-gemini',
          default_base_url: 'https://fixture.invalid',
          capabilities: ['infer', 'auth_oauth'],
          model_capabilities: [],
        },
      ],
      capabilities: ['infer', 'auth_oauth'],
      config_fields: [],
      config_groups: [],
      network: { base_url_field: null, extra_origins: [], field_origins: [] },
      data_compat: {
        config_fields_format: 1,
        private_state_format: 1,
        credentials_format: 1,
        model_metadata_format: 1,
      },
    }
    let status: Record<string, unknown> = { ...session, status: 'pending' }
    const submitted: string[] = []
    await page.route('**/api/v1/vendors*', (route) => route.fulfill({ json: { data: routePage([descriptor]) } }))
    await page.route('**/api/v1/oauth/sessions/init', (route) => route.fulfill({ json: { data: session } }))
    await page.route('**/api/v1/oauth/sessions/choice-session/status', (route) =>
      route.fulfill({ json: { data: status } }),
    )
    await page.route('**/api/v1/oauth/sessions/choice-session/complete', async (route) => {
      const { input: submittedInput } = route.request().postDataJSON()
      expect(submittedInput.type).toBe('manual')
      submitted.push(submittedInput.value)
      if (scenario === 'disabled' || scenario === 'temporary') {
        const code = scenario === 'disabled' ? 'AUTH_LICENSE_SERVICE_DISABLED' : 'AUTH_LICENSES_FAILED'
        const message = 'vendor upstream request failed'
        status =
          scenario === 'disabled'
            ? { status: 'error', code, message }
            : { ...status, last_error: message, error_code: code }
        await route.fulfill({ status: 400, json: { code, error: message, params: {} } })
        return
      }
      const options = [{ value: 'one', label: { 'en-US': 'Project: team-test · Location: us · Tier: standard' } }]
      if (scenario === 'multiple')
        options.push({ value: 'two', label: { 'en-US': 'Project: team-test · Location: eu · Tier: premium' } })
      status =
        submitted.length === 1
          ? {
              ...session,
              status: 'pending',
              auth_url: null,
              choice: {
                label: { 'en-US': 'Confirm organization license' },
                description: { 'en-US': 'Review before binding.' },
                options,
              },
            }
          : { status: 'ready', expires_in: 600 }
      await route.fulfill({ json: { data: status } })
    })
    await page.goto('/providers')
    await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
    await page.getByRole('button', { name: /Organization Fixture.*Business/ }).click()
    await page.getByRole('button', { name: 'Get sign-in link' }).click()
    const field = page.getByLabel('Authorization code or full callback URL')
    await field.fill('fixture-code')
    await page.getByRole('button', { name: 'Complete', exact: true }).click()
    if (scenario === 'disabled' || scenario === 'temporary') {
      const message =
        scenario === 'disabled'
          ? 'The Business AI Code API is not enabled'
          : 'Could not retrieve the organization license list'
      await expect(page.getByRole('alert').filter({ hasText: message })).toBeVisible()
      await expect(page.getByText(message)).toHaveCount(1)
      await expect(page.getByText(/Token exchange|vendor upstream|Try again/)).toHaveCount(0)
      if (scenario === 'disabled') await expect(field).toHaveCount(0)
      else await expect(field).toHaveValue('fixture-code')
      expect(submitted).toEqual(['fixture-code'])
      return
    }
    const confirm = page.getByRole('button', { name: 'Confirm and bind' })
    await expect(confirm).toBeVisible()
    await expect(field).toHaveCount(0)
    await expect(page.getByRole('button', { name: 'Open sign-in page' })).toHaveCount(0)
    await expect(page.getByText('Authorization complete', { exact: true })).toHaveCount(0)
    if (scenario === 'multiple') {
      await expect(confirm).toBeDisabled()
      await page.getByRole('radio', { name: /premium/ }).click()
    } else {
      await expect(page.getByRole('radio', { name: /standard/ })).toBeChecked()
    }
    await confirm.click()
    await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
    expect(submitted).toEqual(['fixture-code', scenario === 'multiple' ? 'two' : 'one'])
  })
}

test('completed OAuth satisfies session credential fields and submits the provider form', async ({ page }) => {
  const manualInput = {
    type: 'text',
    label: { 'en-US': 'Devin token', 'zh-CN': 'Devin 令牌' },
    description: {
      'en-US': 'Paste the local fixture token returned by authorization.',
      'zh-CN': '粘贴授权返回的本地测试令牌。',
    },
    secret: true,
  } as const
  const descriptor = {
    provider_id: 'devin',
    plugin: { id: 'devin', name: 'Devin' },
    catalog_id: 'devin',
    display_name: 'Devin',
    description: 'Local OAuth form regression fixture.',
    channels: [
      {
        id: 'devin',
        name: { 'en-US': 'Devin', 'zh-CN': 'Devin' },
        description: { 'en-US': 'OAuth account', 'zh-CN': 'OAuth 账号' },
        auth: {
          flow: 'authorization_code',
          callback: {
            bind_host: '127.0.0.1',
            redirect_host: '127.0.0.1',
            path: '/callback',
            port: { kind: 'dynamic' },
            manual_redirect_uri: 'chisel-show-auth-token',
          },
          manual_input: manualInput,
        },
        protocol: 'devin-connect',
        default_base_url: 'https://server.codeium.test',
        capabilities: ['infer', 'auth_oauth', 'config_validation'],
        model_capabilities: [],
      },
    ],
    capabilities: ['infer', 'auth_oauth', 'config_validation'],
    config_fields: [
      {
        key: 'apiKey',
        label: { 'en-US': 'Session token', 'zh-CN': '会话令牌' },
        description: {
          'en-US': 'OAuth-created session token or a manually pasted token.',
          'zh-CN': 'OAuth 创建的会话令牌或手动粘贴的令牌。',
        },
        kind: { type: 'string', multiline: false },
        required: true,
        secret: true,
        max_length: 16_384,
      },
    ],
    config_groups: [],
    network: {
      base_url_field: null,
      extra_origins: [{ scheme: 'https', host: 'server.codeium.test' }],
      field_origins: [],
    },
    data_compat: { config_fields_format: 1, private_state_format: 1, credentials_format: 1, model_metadata_format: 1 },
  } satisfies ProviderMetadata
  const fixtureSecret = 'fixture-only-devin-session-token'
  let oauthReady = false
  let initBody: Record<string, unknown> | undefined
  let createBody: Record<string, unknown> | undefined

  await page.route('**/api/v1/vendors*', (route) => route.fulfill({ json: { data: routePage([descriptor]) } }))
  await page.route('**/api/v1/providers/actions/configuration-preview', async (route) => {
    const input = route.request().postDataJSON() as { base_url: string; credentials: Record<string, unknown> }
    expect(input.credentials).toEqual({})
    await route.fulfill({ json: { data: { base_url: input.base_url, issues: [], network_permissions: [] } } })
  })
  await page.route('**/api/v1/oauth/sessions/init', async (route) => {
    initBody = route.request().postDataJSON()
    await route.fulfill({
      json: {
        data: {
          session_id: 'devin-oauth-session',
          vendor_id: 'devin',
          channel: 'devin',
          flow: 'authorization_code',
          auth_url: null,
          callback_mode: 'auto',
          listener_state: 'listening',
          listener_port: 1457,
          redirect_uri: 'http://127.0.0.1:1457/callback',
          fallback_reason: null,
          manual_input: manualInput,
          expires_in: 600,
          interval: 2,
        },
      },
    })
  })
  await page.route('**/api/v1/oauth/sessions/devin-oauth-session/status', async (route) => {
    await route.fulfill({
      json: {
        data: oauthReady
          ? { status: 'ready', expires_in: 600 }
          : {
              status: 'pending',
              auth_url: null,
              callback_mode: 'auto',
              listener_state: 'listening',
              listener_port: 1457,
              redirect_uri: 'http://127.0.0.1:1457/callback',
              fallback_reason: null,
              manual_input: manualInput,
              expires_in: 600,
              interval: 2,
            },
      },
    })
  })
  await page.route('**/api/v1/oauth/sessions/devin-oauth-session/complete', async (route) => {
    expect(route.request().postDataJSON()).toEqual({ input: { type: 'manual', value: fixtureSecret } })
    oauthReady = true
    await route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } })
  })
  const createGate = Promise.withResolvers<void>()
  await page.route('**/api/v1/providers/actions/create-oauth', async (route) => {
    createBody = route.request().postDataJSON()
    await createGate.promise
    await route.fulfill({
      json: {
        data: {
          commit_state: 'committed',
          session_id: route.request().postDataJSON().session_id,
          provider_id: 'devin-provider',
          provider: {
            id: 'devin-provider',
            name: 'Devin',
            vendor: 'devin',
            channel: 'devin',
            protocol: 'devin-connect',
            base_url: 'https://server.codeium.test',
            proxy_mode: 'none',
            vendor_options: {},
            configured_credential_fields: ['apiKey'],
            is_enabled: true,
            created_at: '2026-09-21T00:00:00Z',
            updated_at: '2026-09-21T00:00:00Z',
          },
        },
      },
    })
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /Devin.*OAuth account/ }).click()

  const providerForm = page.locator('form.route-overlay-form')
  const sessionToken = page.getByLabel('Session token', { exact: true })
  await expect(sessionToken).toHaveAttribute('required', '')
  await expect.poll(() => providerForm.evaluate((form: HTMLFormElement) => form.checkValidity())).toBe(false)

  const popupPromise = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in with OAuth' }).click()
  await popupPromise
  await page.getByLabel('Devin token', { exact: true }).fill(fixtureSecret)
  await page.getByRole('button', { name: 'Complete', exact: true }).click()
  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()

  expect(initBody).toMatchObject({ vendor_id: 'devin', channel: 'devin', credentials: {} })
  expect(JSON.stringify(initBody)).not.toContain(fixtureSecret)
  await expect(sessionToken).toHaveValue('')
  await expect(sessionToken).not.toHaveAttribute('required', '')
  await expect.poll(() => providerForm.evaluate((form: HTMLFormElement) => form.checkValidity())).toBe(true)

  // Authorization completion waits for explicit Connect submit rather than auto-saving.
  expect(createBody).toBeUndefined()
  await page.getByRole('button', { name: 'Connect', exact: true }).click()
  await expect
    .poll(() => createBody)
    .toMatchObject({
      session_id: 'devin-oauth-session',
      input: {
        source: { type: 'custom', vendor: 'devin', channel: 'devin' },
        credential: { type: 'none' },
        vendor_options: {},
      },
    })
  expect(JSON.stringify(createBody)).not.toContain(fixtureSecret)
  createGate.resolve()
  await expect(page).toHaveURL(/\/providers\/devin-provider\?view=connection/)
})

test('Provider draft discards OAuth initialization completed after configuration changes', async ({ page }) => {
  const initGate = Promise.withResolvers<void>()
  let initializing = false
  let cancelled = false
  let writes = 0
  await page.route('**/api/v1/oauth/sessions/init', async (route) => {
    initializing = true
    await initGate.promise
    await route.fallback()
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/cancel', async (route) => {
    cancelled = true
    await route.fulfill({ json: { data: null } })
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', (route) =>
    route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } }),
  )
  await page.route('**/api/v1/providers/actions/create-oauth', async (route) => {
    writes += 1
    await route.fulfill({ status: 400, json: { error: 'Stale authorization must not save' } })
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /OpenAI.*Codex.*OAuth account/ }).click()
  const popupPromise = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in with OAuth' }).click()
  const popup = await popupPromise
  try {
    await expect.poll(() => initializing).toBe(true)
    await page.getByLabel('Base URL', { exact: true }).fill('https://new-draft.example/v1')
    initGate.resolve()
    await expect.poll(() => cancelled).toBe(true)
    await expect(page.getByRole('button', { name: 'Sign in with OAuth' })).toBeEnabled()
    await expect(page.getByLabel('Base URL', { exact: true })).toHaveValue('https://new-draft.example/v1')
    expect(writes).toBe(0)
  } finally {
    initGate.resolve()
    if (!popup.isClosed()) await popup.close()
  }
})

test('manual OAuth fallback shows one full callback URL field', async ({ page }) => {
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/complete', async (route) => {
    await route.fulfill({
      status: 400,
      json: {
        error: JSON.stringify({
          code: 'AUTH_CALLBACK_STATE_MISMATCH',
          message: 'callback state does not match',
          params: {},
        }),
      },
    })
  })
  await page.route('**/api/v1/oauth/sessions/init', async (route) => {
    await route.fulfill({
      json: {
        data: {
          session_id: 'oauth-session-1',
          vendor_id: 'openai-codex',
          channel: 'codex',
          flow: 'authorization_code',
          auth_url: 'https://auth.openai.example/authorize',
          callback_mode: 'manual',
          listener_state: 'not_started',
          listener_port: null,
          redirect_uri: 'http://localhost:1457/auth/callback',
          fallback_reason: 'callback_ports_unavailable',
          expires_in: 600,
          interval: 2,
        },
      },
    })
  })
  await page.addInitScript(() => {
    window.open = (url) => {
      sessionStorage.setItem('opened-oauth-url', String(url))
      return null
    }
  })
  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /Codex.*OAuth account/ }).click()
  await page.getByRole('button', { name: 'Sign in with OAuth' }).click()

  await expect
    .poll(() => page.evaluate(() => sessionStorage.getItem('opened-oauth-url')))
    .toBe('https://auth.openai.example/authorize')
  await expect(page.getByLabel('Callback URL')).toHaveCount(1)
  await expect(page.getByRole('button', { name: 'Complete' })).toBeDisabled()
  const callbackUrl = 'http://localhost:1457/auth/callback?code=bad&state=wrong'
  await page.getByLabel('Callback URL').fill(callbackUrl)
  await page.getByRole('button', { name: 'Complete' }).click()
  await expect(page.getByText('The OAuth callback state is invalid. Start authorization again.')).toBeVisible()
  await expect(page.getByLabel('Callback URL')).toHaveValue(callbackUrl)
})

test('Provider detail separates connection, inventory, references, and guarded model drafts', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1080 })
  const provider = {
    id: 'provider-detail',
    name: 'Provider Detail',
    vendor: 'openai',
    protocol: 'openai-compatible',
    base_url: 'https://provider.example/v1',
    proxy_mode: 'none',
    channel: 'default',
    vendor_options: {},
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
  }
  const available = {
    id: 'openai/gpt-test',
    name: 'GPT Test',
    available: true,
    source_kind: 'discovered',
    snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
    selection_policy: 'auto',
    specification: { limit: { context: 128000 }, modalities: null },
    revision: 1,
  }
  const unavailable = {
    ...available,
    id: 'retired-model',
    name: 'Retired Model',
    available: false,
    source_kind: 'manual',
    snapshot_state: { type: 'edited', source: null },
  }
  const detail = {
    ...available,
    pinned_fields: ['name'],
    restorable_fields: ['name'],
    metadata: {
      id: available.id,
      name: available.name,
      description: 'Editable metadata',
      modalities: { input: ['text'], output: ['text'] },
      limit: { context: 128000 },
    },
    extensions: {},
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
  }
  const routeModel = {
    id: 'route-detail',
    model_id: 'client-model',
    display_name: 'Client model',
    balance: 'priority',
    target_provider: provider.id,
    target_model: unavailable.id,
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      {
        id: 'target-detail',
        model_id: 'route-detail',
        backend_kind: 'provider',
        provider_id: provider.id,
        model: unavailable.id,
        weight: 100,
        priority: 1,
        created_at: '2026-08-17T00:00:00Z',
      },
    ],
  }
  let selectionBody: Record<string, unknown> | undefined
  let restoreBody: Record<string, unknown> | undefined
  let routeQueryFails = false

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const path = url.pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    if (path === `/providers/${provider.id}/models` && request.method() === 'GET') {
      await route.fulfill({ json: { data: { ...routePage([available, unavailable]) } } })
      return
    }
    if (path === `/providers/${provider.id}/model` && request.method() === 'GET') {
      const modelId = url.searchParams.get('model_id')
      await route.fulfill({
        json: {
          data: {
            ...detail,
            id: modelId,
            source_kind: modelId === unavailable.id ? unavailable.source_kind : detail.source_kind,
            snapshot_state: modelId === unavailable.id ? unavailable.snapshot_state : detail.snapshot_state,
            available: modelId === unavailable.id ? unavailable.available : detail.available,
            pinned_fields: modelId === unavailable.id ? [] : detail.pinned_fields,
            restorable_fields: modelId === unavailable.id ? [] : detail.restorable_fields,
            metadata: {
              ...detail.metadata,
              id: modelId,
              name: modelId === unavailable.id ? unavailable.name : detail.metadata.name,
            },
          },
        },
      })
      return
    }
    if (path === `/providers/${provider.id}/models/sync` && request.method() === 'POST') {
      await route.fulfill({
        status: 502,
        json: {
          code: 'CATALOG_SCOPE_REFRESH_FAILED',
          error: 'Provider Catalog scope refresh failed. Provider Models were not changed; retry the operation.',
        },
      })
      return
    }
    if (path === `/providers/${provider.id}/model/restore-sync` && request.method() === 'POST') {
      restoreBody = request.postDataJSON()
      await route.fulfill({ json: { data: { ...detail, revision: 2 } } })
      return
    }
    if (path === `/providers/${provider.id}/model/selection` && request.method() === 'PATCH') {
      selectionBody = request.postDataJSON()
      await route.fulfill({ json: { data: { ...detail, selection_policy: selectionBody?.policy, revision: 2 } } })
      return
    }
    await route.fallback()
  })
  await page.route('**/api/v1/models', async (route) => {
    if (routeQueryFails) {
      await route.fulfill({ status: 500, json: { error: 'Route dependency query failed' } })
    } else {
      await route.fulfill({ json: { data: routePage([routeModel]) } })
    }
  })

  await page.goto(`/providers/${provider.id}?view=models`)
  await expect(page.getByRole('heading', { name: provider.name })).toBeVisible()
  const providerBreadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  await expect(providerBreadcrumb.getByRole('link', { name: 'Providers' })).toHaveAttribute('href', '/admin/providers')
  await expect(providerBreadcrumb.getByText(provider.name, { exact: true })).toHaveAttribute('aria-current', 'page')
  const providerViews = page.getByRole('navigation', { name: 'Provider details' })
  await providerViews.getByRole('link', { name: 'Connection settings' }).click()
  const connectionSection = page
    .locator('section')
    .filter({ has: page.getByRole('heading', { name: 'Connection settings', level: 2 }) })
  // 表单位于 60rem 设置列，不随 120rem 容器拉伸。
  await expect
    .poll(async () => Math.round((await connectionSection.locator('form').boundingBox())?.width ?? 0))
    .toBeLessThanOrEqual(960)
  await providerViews.getByRole('link', { name: 'Upstream models' }).click()
  await expect(page.getByRole('link', { name: 'Connection settings' })).toBeVisible()
  await expect(page.getByRole('link', { name: 'Upstream models' })).toHaveAttribute('aria-current', 'page')
  const modelTable = page.getByRole('table', { name: 'Models from this provider' })
  const modelTableContainer = modelTable.locator('xpath=..')
  expect(await modelTableContainer.evaluate((element) => element.scrollWidth)).toBeLessThanOrEqual(
    await modelTableContainer.evaluate((element) => element.clientWidth),
  )
  await expect(page.getByRole('button', { name: 'Clear filters' })).toBeVisible()
  await expect(page.locator('#provider-model-search-desktop')).toBeVisible()
  await expect(modelTable.locator('input')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Show filter menu for Status' })).toBeVisible()
  await expect
    .poll(() =>
      modelTable
        .getByRole('columnheader')
        .first()
        .evaluate((header) => Math.round(header.getBoundingClientRect().height)),
    )
    .toBeLessThanOrEqual(56)
  await expect(page.getByRole('row').filter({ hasText: /GPT Test.*openai\/gpt-test/ })).toBeVisible()
  await expect(page.getByRole('row').filter({ hasText: /Retired Model.*retired-model/ })).toHaveCount(0)
  await expect(page.getByRole('link', { name: 'Edit' })).toHaveCount(0)
  await expect(page.getByText('Use synced status')).toBeHidden()
  await page
    .getByRole('row')
    .filter({ hasText: /GPT Test.*openai\/gpt-test/ })
    .getByRole('cell')
    .filter({ hasText: /GPT Test.*openai\/gpt-test/ })
    .click()
  await expect(page).toHaveURL(/view=models&model=openai%2Fgpt-test/)
  await expect(page.getByText('Pinned', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Restore sync Name', exact: true }).click()
  await expect(page.getByText('Field restored to its synced value.')).toBeVisible()
  expect(restoreBody).toMatchObject({ model_id: 'openai/gpt-test', revision: 1, fields: ['name'] })
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(modelTable).toBeVisible()
  await page.getByRole('button', { name: 'Show filter menu for Status' }).click()
  let availabilityFilterDialog = page.getByRole('dialog', { name: 'Filter by Status' })
  await availabilityFilterDialog.locator('[data-slot="select-trigger"][aria-label="Status"]').click()
  await page.getByRole('option', { name: 'All models', exact: true }).click()
  await expect(page.getByRole('row').filter({ hasText: /Retired Model.*retired-model/ })).toHaveCount(0)
  await availabilityFilterDialog.getByRole('button', { name: 'Apply' }).click()
  await expect(modelTable.getByRole('row').filter({ hasText: /Retired Model.*retired-model/ })).toBeVisible()
  const modelColumns = await modelTable.evaluate((table) => {
    const starts = (columns: Element[]) =>
      columns.slice(0, 4).map((column) => Math.round(column.getBoundingClientRect().left))
    const rows = Array.from(table.querySelectorAll('tbody tr')).filter((row) =>
      /GPT Test.*openai\/gpt-test|Retired Model.*retired-model/s.test(row.textContent ?? ''),
    )
    return {
      header: starts(Array.from(table.querySelectorAll('thead th'))),
      rows: rows.map((row) => starts(Array.from(row.children))),
    }
  })
  expect(modelColumns.rows).toEqual([modelColumns.header, modelColumns.header])
  await expect(page.getByRole('link', { name: 'Linked models' })).toBeVisible()
  await page.getByRole('button', { name: 'Sync models' }).click()
  await expect(page.locator('[data-sonner-toast]').getByRole('button', { name: 'Retry', exact: true })).toBeVisible()
  await expect(modelTable.getByRole('row').filter({ hasText: /GPT Test.*openai\/gpt-test/ })).toBeVisible()
  await expect(modelTable.getByRole('row').filter({ hasText: /Retired Model.*retired-model/ })).toBeVisible()

  await page.getByRole('button', { name: 'Show filter menu for Status' }).click()
  availabilityFilterDialog = page.getByRole('dialog', { name: 'Filter by Status' })
  await availabilityFilterDialog.locator('[data-slot="select-trigger"][aria-label="Status"]').click()
  await page.getByRole('option', { name: 'Unavailable', exact: true }).click()
  await availabilityFilterDialog.getByRole('button', { name: 'Apply' }).click()
  await page.locator('#provider-model-search-desktop').fill('retired')
  const retiredModelRow = page.getByRole('row').filter({ hasText: /Retired Model.*retired-model/ })
  await expect(retiredModelRow).toBeVisible()
  await expect(page.getByRole('link', { name: 'Used by 1 model', exact: true })).toBeVisible()

  await retiredModelRow
    .getByRole('cell')
    .filter({ hasText: /Retired Model.*retired-model/ })
    .click()
  await expect(page).toHaveURL(/view=models&model=retired-model/)
  await expect(page.getByRole('heading', { name: 'Retired Model', level: 2 })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Save model' })).toBeVisible()
  await page.locator('#provider-model-name').fill('Unsaved name')
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(page.getByRole('alertdialog', { name: 'Discard unsaved model changes?' })).toBeVisible()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(page.locator('#provider-model-name')).toHaveValue('Unsaved name')

  await page.getByLabel('Availability when adding models').click()
  await page.getByRole('option', { name: "Don't allow" }).click()
  await expect.poll(() => selectionBody?.policy).toBe('force_disabled')
  await expect(page.locator('#provider-model-name')).toHaveValue('Unsaved name')
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await page
    .getByRole('row')
    .filter({ hasText: /Retired Model.*retired-model/ })
    .getByRole('cell')
    .filter({ hasText: /Retired Model.*retired-model/ })
    .click()
  await page.getByRole('button', { name: 'Model actions' }).click()
  await page.getByRole('menuitem', { name: 'Remove manually added model…' }).click()
  await expect(page.getByRole('alertdialog', { name: 'Delete Retired Model?' })).toBeVisible()
  await expect(page.getByRole('link', { name: /client-model.*retired-model/ })).toBeVisible()
  await page.getByRole('alertdialog', { name: 'Delete Retired Model?' }).getByRole('button', { name: 'Cancel' }).click()
  await expect(page.getByRole('alertdialog', { name: 'Delete Retired Model?' })).toHaveCount(0)
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()

  await page.getByRole('link', { name: 'Linked models' }).click()
  await expect(page.getByRole('link', { name: 'client-model' })).toBeVisible()
  await expect(page.getByText('retired-model', { exact: true })).toBeVisible()
  const references = page.getByRole('table', { name: 'Linked models' })
  await expect(references.getByRole('columnheader')).toHaveText(['Client model', 'Upstream model', 'Priority'])
  await expect(page.getByText('These models send requests to this provider')).toHaveCount(0)
  routeQueryFails = true
  await page.goto(`/providers/${provider.id}?view=models`)
  await page.getByRole('button', { name: 'Show filter menu for Status' }).click()
  availabilityFilterDialog = page.getByRole('dialog', { name: 'Filter by Status' })
  await availabilityFilterDialog.locator('[data-slot="select-trigger"][aria-label="Status"]').click()
  await page.getByRole('option', { name: 'Unavailable', exact: true }).click()
  await availabilityFilterDialog.getByRole('button', { name: 'Apply' }).click()
  await page
    .getByRole('row')
    .filter({ hasText: /Retired Model.*retired-model/ })
    .getByRole('cell')
    .filter({ hasText: /Retired Model.*retired-model/ })
    .click()
  await page.getByRole('button', { name: 'Model actions' }).click()
  await page.getByRole('menuitem', { name: 'Remove manually added model…' }).click()
  await expect(page.getByText('Stravia could not check where this model is used.')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Remove from list' })).toBeDisabled()
})

test('Provider deletion prevents duplicate requests and dismissal until deletion and refresh settle', async ({
  page,
}) => {
  const provider = detailProvider('delete-provider', { name: 'Delete Provider' })
  const successfulDelete = Promise.withResolvers<void>()
  const refresh = Promise.withResolvers<void>()
  let deletes = 0
  let deleted = false
  let refreshing = false

  await page.route('**/api/v1/providers', async (route) => {
    if (deleted) {
      refreshing = true
      await refresh.promise
    }
    await route.fulfill({ json: { data: routePage(deleted ? [] : [provider]) } })
  })
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
  await page.route(`**/api/v1/providers/${provider.id}`, async (route) => {
    if (route.request().method() !== 'DELETE') return route.fallback()
    deletes++
    await successfulDelete.promise
    deleted = true
    await route.fulfill({ status: 204 })
  })

  try {
    await page.goto('/providers')
    await page.getByRole('button', { name: `More actions for ${provider.name}` }).click()
    await page.getByRole('menuitem', { name: 'Delete provider…' }).click()
    const dialog = page.getByRole('alertdialog', { name: `Delete ${provider.name}?` })
    const confirm = dialog.getByRole('button', { name: /Delete provider/ })
    await expect(confirm).toBeEnabled()
    // 同一事件轮次里的第二次点击早于 DOM 禁用更新，必须由提交守卫挡住。
    await confirm.evaluate((button: HTMLButtonElement) => {
      button.click()
      button.click()
    })
    await expect.poll(() => deletes).toBe(1)
    await expect(confirm).toBeDisabled()
    await expect(confirm).toHaveAttribute('aria-busy', 'true')
    await expect(confirm.getByRole('status')).toBeVisible()
    await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeDisabled()
    await page.keyboard.press('Escape')
    await page.mouse.click(5, 400)
    await expect(dialog).toBeVisible()
    await page.screenshot({ path: test.info().outputPath('provider-delete-pending.png'), animations: 'disabled' })

    successfulDelete.resolve()
    await expect.poll(() => refreshing).toBe(true)
    await expect(confirm).toBeDisabled()
    await page.keyboard.press('Escape')
    await expect(dialog).toBeVisible()
    refresh.resolve()
    await expect(dialog).toBeHidden()
    await expect(page.getByRole('row').filter({ hasText: provider.name })).toHaveCount(0)
    expect(deletes).toBe(1)
  } finally {
    successfulDelete.resolve()
    refresh.resolve()
  }
})

for (const method of ['PATCH', 'DELETE'] as const) {
  for (const outcome of ['unknown', 'committed'] as const) {
    test(`Provider ${method} ${outcome} blocks replay on failed verification`, async ({ page }) => {
      const provider = detailProvider('verify-write')
      let writes = 0
      await page.route('**/api/v1/providers', (route) =>
        writes
          ? route.fulfill({ status: 500, json: { error: 'List unavailable' } })
          : route.fulfill({ json: { data: routePage([provider]) } }),
      )
      await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
      await page.route(`**/api/v1/providers/${provider.id}`, (route) => {
        expect(route.request().method()).toBe(method)
        writes++
        return route.fulfill({
          status: 500,
          json:
            outcome === 'unknown'
              ? { error: 'Unclassified failure' }
              : { code: 'OPERATION_COMMITTED', commit_state: 'committed', message: 'Saved', retryable: false },
        })
      })
      await page.goto('/providers')
      const menu = page.getByRole('button', { name: `More actions for ${provider.name}` })
      const action = page.getByRole('menuitem', { name: method === 'DELETE' ? 'Delete provider…' : 'Disable provider' })
      await menu.click()
      await action.click()
      if (method === 'DELETE')
        await page
          .getByRole('alertdialog')
          .getByRole('button', { name: /Delete provider/ })
          .click()
      await expect(
        page.getByText(outcome === 'unknown' ? /Could not confirm the change/ : /The change was saved, but/),
      ).toBeVisible()
      await expect(page.getByRole('alertdialog')).toHaveCount(0)
      await menu.click()
      await expect(action).toBeDisabled()
      expect(writes).toBe(1)
    })
  }
}

for (const locale of ['en-US', 'zh-CN']) {
  test(`provider deletion distinguishes shared models from models losing multiple destinations (${locale})`, async ({
    page,
  }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    if (locale === 'zh-CN') await page.setViewportSize({ width: 320, height: 850 })
    const provider = {
      id: 'shortcut-provider',
      name: 'Shortcut Provider',
      vendor: 'openai-compatible',
      channel: 'default',
      protocol: 'openai-compatible',
      base_url: 'https://fixture.example/v1',
      proxy_mode: 'none',
      is_enabled: true,
      created_at: '2026-08-17T00:00:00Z',
      updated_at: '2026-08-17T00:00:00Z',
    }
    const destination = {
      id: 'shortcut-first',
      model_id: 'shortcut-route',
      backend_kind: 'provider',
      provider_id: provider.id,
      model: 'first-upstream',
      enabled: true,
      priority: 3,
      first_token_timeout_ms: 42000,
      target_retry_budget: 4,
      target_cooldown_ms: 9000,
      thinking_level_map: [{ level: 'high', control: { type: 'effort', value: 'high' } }],
      created_at: provider.created_at,
    }
    const second = { ...destination, id: 'shortcut-second', model: 'second-upstream' }
    const retained = {
      ...destination,
      id: 'shortcut-retained',
      provider_id: 'other-provider',
      model: 'retained-upstream',
    }
    const model = {
      id: 'shortcut-route',
      model_id: 'shortcut-model',
      display_name: 'Shortcut Model',
      balance: 'traffic_equalization',
      target_provider: provider.id,
      target_model: destination.model,
      is_enabled: true,
      created_at: provider.created_at,
      targets: [destination, second, retained],
    }
    const orphan = {
      ...model,
      id: 'orphan',
      model_id: 'orphan-model',
      display_name: null,
      targets: [
        destination,
        { ...second, enabled: false },
        {
          id: 'worker-backup',
          backend_kind: 'worker',
          worker_id: 'worker-one',
          engine_id: 'local-engine',
          model: 'offline-copy',
          enabled: false,
        },
      ],
    }
    let providerDeletes = 0
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
    await page.route(`**/api/v1/providers/${provider.id}`, async (route) => {
      expect(route.request().method()).toBe('DELETE')
      providerDeletes += 1
      await route.fulfill({ status: 204 })
    })
    await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([model, orphan]) } }))
    await page.goto('/providers')
    await page
      .getByRole('button', {
        name: locale === 'en-US' ? 'More actions for Shortcut Provider' : 'Shortcut Provider 的更多操作',
      })
      .click()
    await page.getByRole('menuitem', { name: locale === 'en-US' ? 'Delete provider…' : '删除供应商…' }).click()
    const dialog = page.getByRole('alertdialog')
    const providerDeleteLabel = locale === 'en-US' ? 'Delete provider' : '删除供应商'
    const orphanRow = dialog.getByRole('listitem').filter({ hasText: 'orphan-model' })
    await expect(orphanRow).toContainText(locale === 'en-US' ? 'Delete model' : '一并删除模型')
    await expect(orphanRow).toContainText('first-upstream')
    await expect(orphanRow).toContainText('second-upstream')
    await expect(orphanRow).toContainText('worker-one / local-engine · offline-copy')
    const shared = dialog.getByRole('listitem').filter({ hasText: 'Shortcut Model' })
    await expect(shared).toContainText(locale === 'en-US' ? 'Keep model' : '保留模型')
    await expect(shared).not.toContainText('retained-upstream')
    const bounds = (await dialog.boundingBox())!
    expect(bounds.x).toBeGreaterThanOrEqual(0)
    expect(bounds.x + bounds.width).toBeLessThanOrEqual(locale === 'zh-CN' ? 320 : 1280)
    await dialog.getByRole('button', { name: providerDeleteLabel, exact: true }).click()
    await expect.poll(() => providerDeletes).toBe(1)
  })
}

test('provider shortcut refreshes a stale destination count before deleting', async ({ page }) => {
  const provider = {
    id: 'stale-provider',
    name: 'Stale Provider',
    vendor: 'openai-compatible',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://fixture.example/v1',
    proxy_mode: 'none',
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
  }
  const target = {
    id: 'stale-target',
    backend_kind: 'provider',
    provider_id: provider.id,
    model: 'upstream',
    enabled: true,
  }
  const model = {
    id: 'stale-route',
    model_id: 'stale-model',
    display_name: null,
    balance: 'traffic_equalization',
    target_provider: provider.id,
    target_model: target.model,
    is_enabled: true,
    created_at: provider.created_at,
    targets: [target, { ...target, id: 'removed-target', provider_id: 'other-provider' }],
  }
  let refreshed = false
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  await page.route('**/api/v1/models', (route) =>
    route.fulfill({ json: { data: routePage([refreshed ? { ...model, targets: [target] } : model]) } }),
  )
  await Promise.all([page.waitForResponse('**/api/v1/models'), page.goto('/providers')])
  await page.getByRole('button', { name: 'More actions for Stale Provider' }).click()
  refreshed = true
  await page.getByRole('menuitem', { name: 'Delete provider…' }).click()
  const dialog = page.getByRole('alertdialog')
  await expect(dialog.getByRole('listitem')).toContainText('Delete model')
  await expect(dialog.getByRole('button', { name: 'Delete provider' })).toBeEnabled()
})

test('provider deletion rejects stale impact on refetch failure and retries without removing shared models', async ({
  page,
}) => {
  const provider = detailProvider('retry-impact')
  const target = { id: 'mine', backend_kind: 'provider', provider_id: provider.id, enabled: true, model: 'mine' }
  const model = {
    id: 'shared',
    model_id: 'shared',
    targets: [target, { ...target, id: 'other', provider_id: 'other', model: 'kept' }],
  }
  let fail = false
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  await page.route('**/api/v1/models', (route) =>
    fail
      ? route.fulfill({ status: 503, json: { error: 'Fixture unavailable' } })
      : route.fulfill({ json: { data: routePage([model]) } }),
  )
  await Promise.all([page.waitForResponse('**/api/v1/models'), page.goto('/providers')])
  await page.getByRole('button', { name: `More actions for ${provider.name}` }).click()
  fail = true
  await page.getByRole('menuitem', { name: 'Delete provider…' }).click()
  const dialog = page.getByRole('alertdialog')
  const confirm = dialog.getByRole('button', { name: 'Delete provider' })
  await expect(dialog).toContainText('could not check which models')
  await expect(confirm).toBeDisabled()
  await expect(dialog.getByRole('listitem')).toHaveCount(0)
  fail = false
  await dialog.getByRole('button', { name: 'Retry' }).click()
  await expect(dialog).toContainText('Destinations to delete: 1. All models will be kept.')
  await expect(dialog.getByRole('listitem')).toContainText('Keep model')
  await expect(confirm).toBeEnabled()
})

test('dependency previews allow referenced Provider deletion and explain Route deletion effects', async ({ page }) => {
  const provider = {
    id: 'provider-used',
    name: 'Used Provider',
    vendor: 'openai-compatible',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://used.example/v1',
    proxy_mode: 'none',
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
  }
  const safeProvider = { ...provider, id: 'provider-safe', name: 'Safe Provider' }
  const routeModel = {
    id: 'route-used',
    model_id: 'used-route',
    display_name: null,
    balance: 'priority',
    target_provider: provider.id,
    target_model: 'upstream',
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      {
        id: 'target-used',
        model_id: 'route-used',
        backend_kind: 'provider',
        provider_id: provider.id,
        model: 'upstream',
        enabled: true,
        priority: 1,
        created_at: '2026-08-17T00:00:00Z',
      },
    ],
  }
  let providerDeletes = 0

  await page.route('**/api/v1/providers**', async (route) => {
    if (route.request().method() === 'DELETE') {
      providerDeletes += 1
      return route.fulfill({ status: 204 })
    }
    await route.fulfill({ json: { data: routePage(providerDeletes ? [provider] : [provider, safeProvider]) } })
  })
  await page.route('**/api/v1/models', async (route) => {
    await route.fulfill({ json: { data: routePage([routeModel]) } })
  })
  await page.route('**/api/v1/projects', async (route) => {
    await route.fulfill({
      json: {
        data: {
          items: [
            {
              id: 'project-used',
              name: 'Production',
              is_enabled: true,
              allow_all_models: false,
              model_ids: [routeModel.id],
            },
          ],
          total: 1,
        },
      },
    })
  })
  await page.route('**/api/v1/api-keys', async (route) => {
    await route.fulfill({
      json: {
        data: {
          items: [
            {
              id: 'key-used',
              key: 'sk-test',
              name: 'Production key',
              is_enabled: true,
              project_id: 'project-used',
              transparent_injection_enabled: false,
              created_at: '2026-08-17T00:00:00Z',
              updated_at: '2026-08-17T00:00:00Z',
            },
          ],
          total: 1,
        },
      },
    })
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: `More actions for ${provider.name}` }).click()

  await page.getByRole('menuitem', { name: 'Delete provider…' }).click()
  const impact = page.getByRole('alertdialog', { name: `Delete ${provider.name}?` })
  await expect(impact.getByRole('listitem')).toContainText('used-route')
  await expect(impact.getByRole('listitem')).toContainText('upstream')
  await expect(impact.getByRole('button', { name: 'Delete provider' })).toBeEnabled()
  expect(providerDeletes).toBe(0)
  await page.getByRole('button', { name: 'Cancel' }).click()
  await page.getByRole('button', { name: `More actions for ${safeProvider.name}` }).click()
  await page.getByRole('menuitem', { name: 'Delete provider…' }).click()
  await expect(page.getByRole('alertdialog', { name: `Delete ${safeProvider.name}?` })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Delete provider' })).toBeEnabled()
  await page.getByRole('button', { name: 'Delete provider' }).click()
  await expect.poll(() => providerDeletes).toBe(1)
  await expect(page.getByRole('button', { name: `More actions for ${safeProvider.name}` })).toHaveCount(0)
  await expect(page.getByRole('button', { name: `More actions for ${provider.name}` })).toBeVisible()

  await page.goto('/models')
  await page.getByRole('button', { name: `More actions for ${routeModel.model_id}` }).click()
  await page.getByRole('menuitem', { name: 'Delete model…' }).click()
  await expect(page.getByRole('alertdialog', { name: `Delete ${routeModel.model_id}?` })).toBeVisible()
  await expect(page.getByText('1 API key permission will be removed')).toBeVisible()
  await expect(page.getByText('Production key', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Cancel' }).click()
})

test('creating a Provider opens its saved detail and recovers automatic model sync', async ({ page }) => {
  const createdProvider = {
    id: 'created-provider',
    name: 'Created Provider',
    vendor: 'openai-compatible',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://created.example/v1',
    proxy_mode: 'none',
    vendor_options: {},
    configured_credential_fields: ['apiKey'],
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
  }
  let created = false
  let createBody: Record<string, unknown> | undefined
  let syncCalls = 0
  const initialSync = Promise.withResolvers<void>()
  const savedSummary = {
    checked_at: '2026-10-12T10:00:00.000Z',
    source: 'manual_sync',
    record_id: 'created-sync',
    added: 3,
    missing: 1,
    restored: 2,
    deprecated: 0,
    deprecation_cleared: 0,
    specification_updated: 0,
    outcome: 'success',
    error: null,
  }
  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage(created ? [createdProvider] : []) } })
      return
    }
    if (path === '/providers' && request.method() === 'POST') {
      createBody = request.postDataJSON()
      created = true
      await route.fulfill({ json: { data: createdProvider } })
      return
    }
    if (path === `/providers/${createdProvider.id}/models/sync` && request.method() === 'POST') {
      syncCalls += 1
      if (syncCalls === 1) {
        await initialSync.promise
        await route.fulfill({
          status: 502,
          json: { error: 'The model service did not respond. Try syncing again.', commit_state: 'none' },
        })
        return
      }
      await route.fulfill({ json: { data: savedSummary } })
      return
    }
    if (path === `/providers/${createdProvider.id}/models/sync-state`) {
      await route.fulfill({
        json: {
          data: {
            automatic_sync: true,
            in_progress: false,
            pause_reason: null,
            last_check: syncCalls > 1 ? savedSummary : null,
            has_successful_sync: syncCalls > 1,
          },
        },
      })
      return
    }
    if (path === `/providers/${createdProvider.id}/models` && request.method() === 'GET') {
      await route.fulfill({ json: { data: { ...routePage([]) } } })
      return
    }
    await route.fallback()
  })

  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await page.getByRole('button', { name: /^OpenAI Compatible / }).click()
  await page.getByLabel('Connection name').fill(createdProvider.name)
  await page.getByLabel('Base URL').fill(createdProvider.base_url)
  await page.getByLabel('API key', { exact: true }).fill('fixture-only-provider-secret')
  await page.getByRole('button', { name: 'Connect', exact: true }).click()

  await expect
    .poll(() => createBody)
    .toMatchObject({
      name: createdProvider.name,
      source: {
        type: 'custom',
        vendor: 'openai-compatible',
        channel: 'default',
        protocol: 'openai-compatible',
        base_url: createdProvider.base_url,
      },
      credential: { type: 'fields', values: { apiKey: 'fixture-only-provider-secret' } },
    })
  await expect(page).toHaveURL(new RegExp(`/providers/${createdProvider.id}\\?view=models`))
  await expect(page.getByRole('heading', { name: createdProvider.name })).toBeVisible()
  await expect(page.getByText('Syncing models…')).toBeVisible()
  await expect(page.getByRole('link', { name: 'New model from this provider' })).toHaveCount(0)

  initialSync.resolve()
  await expect(page.getByText("Connection saved, but models couldn't be synced")).toBeVisible()
  await page.getByRole('button', { name: 'Try again' }).click()
  const syncToast = page.locator('[data-sonner-toast]').filter({ hasText: 'Model changes saved' })
  await expect(syncToast).toBeVisible()
  await expect(syncToast).toContainText('Added 3 · No longer offered 1 · Offered again 2')
  await expect(page.locator('.route-page').getByText('Model changes saved', { exact: true })).toHaveCount(0)
  const freshness = page.locator('p').filter({ hasText: 'Last checked' })
  await expect(freshness).toBeVisible()
  await expect(freshness).toContainText('Added 3')
  await expect(freshness).toContainText('No longer offered 1')
  await expect(freshness).toContainText('Offered again 2')
  await expect.poll(() => syncCalls).toBe(2)
  await page.goto(`/providers/${createdProvider.id}?view=models&sync=created`)
  await expect(page).toHaveURL(`/admin/providers/${createdProvider.id}?view=models`)
  await expect(page.getByRole('heading', { name: createdProvider.name })).toBeVisible()
  expect(syncCalls).toBe(2)
})

test('visible provider model actions bind exact IDs and keep inventory open', async ({ page }) => {
  const provider = {
    id: 'provider-primary',
    name: 'Primary Provider',
    vendor: 'openai-compatible',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://primary.example/v1',
    proxy_mode: 'none',
    is_enabled: true,
    created_at: '2026-08-21T00:00:00Z',
    updated_at: '2026-08-21T00:00:00Z',
  }
  const providerModels = [
    {
      id: 'gpt-existing',
      name: 'GPT Existing',
      route_purposes: ['inference'],
      available: true,
      source_kind: 'discovered',
      snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
      selection_policy: 'auto',
      specification: { limit: { context: 128000 }, modalities: null },
      revision: 1,
    },
    {
      id: 'gpt-new',
      name: 'GPT New',
      route_purposes: ['inference'],
      available: true,
      source_kind: 'discovered',
      snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
      selection_policy: 'auto',
      specification: { limit: { context: 128000 }, modalities: null },
      revision: 1,
    },
  ]
  let routes = [
    {
      id: 'route-existing',
      model_id: 'gpt-existing',
      purpose: 'inference',
      display_name: null,
      balance: 'weighted',
      target_provider: 'provider-secondary',
      target_model: 'gpt-existing',
      is_enabled: true,
      created_at: '2026-08-21T00:00:00Z',
      targets: [
        {
          id: 'target-secondary',
          model_id: 'route-existing',
          provider_id: 'provider-secondary',
          model: 'gpt-existing',
          weight: 100,
          priority: 1,
          created_at: '2026-08-21T00:00:00Z',
        },
      ],
    },
    {
      id: 'route-near-match',
      model_id: 'GPT-NEW',
      display_name: null,
      balance: 'weighted',
      target_provider: 'provider-secondary',
      target_model: 'gpt-new',
      is_enabled: true,
      created_at: '2026-08-21T00:00:00Z',
      targets: [
        {
          id: 'target-near-match',
          model_id: 'route-near-match',
          provider_id: 'provider-secondary',
          model: 'gpt-new',
          weight: 100,
          priority: 1,
          created_at: '2026-08-21T00:00:00Z',
        },
      ],
    },
  ]
  const bindBodies: Record<string, unknown>[] = []

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    if (path === `/providers/${provider.id}/models` && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage(providerModels) } })
      return
    }
    await route.fallback()
  })
  await page.route('**/api/v1/models**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/models' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage(routes) } })
      return
    }
    if (path === '/models/actions/bind' && request.method() === 'POST') {
      const input = request.postDataJSON() as Record<string, unknown>
      bindBodies.push(input)
      if (input.model === 'gpt-existing') {
        routes = [
          {
            ...routes[0],
            targets: [
              ...routes[0].targets,
              {
                id: 'target-primary',
                backend_kind: 'provider',
                model_id: 'route-existing',
                provider_id: provider.id,
                model: 'gpt-existing',
                priority: 2,
                created_at: '2026-08-21T00:00:00Z',
              },
            ],
          },
          ...routes.slice(1),
        ]
        await route.fulfill({ json: { data: routes[0] } })
        return
      }
      const created = {
        id: 'route-new',
        model_id: 'gpt-new',
        display_name: providerModels[1].name,
        balance: 'traffic_equalization',
        target_provider: provider.id,
        target_model: 'gpt-new',
        is_enabled: true,
        created_at: '2026-08-21T00:00:00Z',
        targets: [
          {
            id: 'target-new',
            backend_kind: 'provider',
            model_id: 'route-new',
            created_at: '2026-08-21T00:00:00Z',
            provider_id: provider.id,
            model: 'gpt-new',
            priority: 1,
          },
        ],
      }
      routes = [...routes, created]
      await route.fulfill({ json: { data: created } })
      return
    }
    await route.fallback()
  })

  await page.goto(`/providers/${provider.id}?view=models`)
  const existingAction = page.getByRole('button', { name: 'Bind gpt-existing to a model' })
  await expect(existingAction).toHaveText('Add to existing model')

  await existingAction.click()
  const existingToast = page
    .locator('[data-sonner-toast]')
    .filter({ hasText: 'Added this provider to model gpt-existing.' })
  await expect(existingToast).toBeVisible()
  await expect(page.locator('.route-page').getByText('Added this provider to model gpt-existing.')).toHaveCount(0)
  expect(bindBodies[0]).toEqual({ backend_kind: 'provider', provider_id: provider.id, model: 'gpt-existing' })

  const newAction = page.getByRole('button', { name: 'Bind gpt-new to a model' })
  await expect(newAction).toHaveText('Bind model')
  await newAction.click()
  const createdToast = page.locator('[data-sonner-toast]').filter({ hasText: 'Created model gpt-new.' })
  await expect(createdToast).toBeVisible()
  await expect(page.locator('.route-page').getByText('Created model gpt-new.')).toHaveCount(0)
  await expect(page).toHaveURL(`/admin/providers/${provider.id}?view=models`)
  expect(bindBodies[1]).toEqual({ backend_kind: 'provider', provider_id: provider.id, model: 'gpt-new' })

  await page.goto('/models')
  const modelsTable = page.getByRole('table')
  await expect(modelsTable.getByText('GPT New', { exact: true })).toBeVisible()
  await expect(modelsTable.getByText('gpt-new', { exact: true })).toBeVisible()
})

test('provider model catalog prompts to confirm purpose for multi-purpose models and allows adding another purpose', async ({
  page,
}) => {
  const provider = {
    id: 'provider-multi',
    name: 'OpenAI Multi',
    vendor: 'openai',
    protocol: 'openai-compatible',
    base_url: 'https://api.openai.com/v1',
    proxy_mode: 'none',
    channel: 'default',
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: '2026-08-21T00:00:00Z',
    updated_at: '2026-08-21T00:00:00Z',
  }
  const providerModels = [
    {
      id: 'gpt-5.4',
      name: 'GPT-5.4',
      route_purposes: ['inference', 'web_search'],
      available: true,
      source_kind: 'discovered',
      snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
      selection_policy: 'auto',
      specification: { limit: { context: 400000 }, modalities: { input: ['text', 'image'], output: ['text'] } },
      revision: 1,
    },
  ]
  let routes: Array<Record<string, unknown>> = []
  const bindBodies: Record<string, unknown>[] = []

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage([provider]) } })
      return
    }
    if (path === `/providers/${provider.id}/models` && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage(providerModels) } })
      return
    }
    await route.fallback()
  })
  await page.route('**/api/v1/models**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/models' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage(routes) } })
      return
    }
    if (path === '/models/actions/bind' && request.method() === 'POST') {
      const input = request.postDataJSON() as Record<string, unknown>
      bindBodies.push(input)
      const modelId = (input.route_id as string | undefined) ?? (input.model as string)
      const purpose = (input.purpose as string | undefined) ?? 'inference'
      const created = {
        id: `route-${modelId}`,
        model_id: modelId,
        display_name: 'GPT-5.4',
        purpose,
        balance: 'traffic_equalization',
        is_enabled: true,
        created_at: '2026-12-09T00:00:00Z',
        targets: [
          {
            id: `target-${modelId}`,
            backend_kind: 'provider',
            model_id: `route-${modelId}`,
            provider_id: provider.id,
            model: input.model,
            enabled: true,
            priority: 1,
            created_at: '2026-12-09T00:00:00Z',
          },
        ],
      }
      routes = [...routes, created]
      await route.fulfill({ json: { data: created } })
      return
    }
    await route.fallback()
  })

  await page.goto(`/providers/${provider.id}?view=models`)
  const addButton = page.getByRole('button', { name: 'Bind gpt-5.4 to a model' })
  await expect(addButton).toHaveText('Bind model')

  // Clicking a multi-purpose model opens the secondary confirmation dialog instead of binding immediately.
  await addButton.click()
  const dialog = page.getByRole('dialog', { name: 'Confirm model addition' })
  await expect(dialog).toBeVisible()
  expect(bindBodies).toHaveLength(0)

  // Choose Web Search and confirm.
  await dialog.getByRole('radio', { name: /Web Search/i }).click()
  await dialog.getByRole('button', { name: 'Create model' }).click()
  await expect(dialog).toBeHidden()
  expect(bindBodies[0]).toEqual({
    backend_kind: 'provider',
    purpose: 'web_search',
    provider_id: provider.id,
    model: 'gpt-5.4',
  })

  // Now the model is used by 1 model, and the "+" button lets the user add the remaining purpose (Inference).
  const addAnotherButton = page.getByRole('button', { name: 'Add gpt-5.4 for another purpose' })
  await expect(addAnotherButton).toBeVisible()
  await addAnotherButton.click()
  await expect(dialog).toBeVisible()
  await expect(dialog.getByRole('radio', { name: /Inference/ })).toHaveAttribute('aria-checked', 'true')
  await expect(dialog.getByLabel('New model ID')).toHaveValue('gpt-5.4-inference')

  await dialog.getByRole('button', { name: 'Create model' }).click()
  await expect(dialog).toBeHidden()
  expect(bindBodies[1]).toEqual({
    backend_kind: 'provider',
    route_id: 'gpt-5.4-inference',
    purpose: 'inference',
    provider_id: provider.id,
    model: 'gpt-5.4',
  })
  await expect(page.getByRole('link', { name: 'Used by 2 models' })).toBeVisible()
  await expect(addAnotherButton).toHaveCount(0)
})

const listProviders = [
  {
    id: 'zeta-provider',
    name: 'Zeta Service',
    vendor: 'openai',
    protocol: 'openai-compatible',
    base_url: 'https://zeta.example/v1',
    proxy_mode: 'none',
    channel: 'default',
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  },
  {
    id: 'alpha-provider',
    name: 'Alpha Service',
    vendor: 'openai-codex',
    protocol: 'open-responses',
    base_url: 'https://alpha.example/v1',
    proxy_mode: 'none',
    channel: 'codex',
    oauth_status: 'disconnected',
    configured_credential_fields: [],
    is_enabled: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  },
]

test('duplicate names retain independent activity, cost and actions after filtering and sorting', async ({ page }) => {
  const data = [3, 2, 1].map((available, index) => ({
    ...listProviders[0],
    id: 'duplicate-' + index,
    name: 'Same provider',
    protocol: index === 1 ? 'anthropic-messages' : 'openai-compatible',
    model_inventory: { total: 3, available, last_check: null, in_progress: false, route_purposes: ['inference'] },
  }))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(data) } }))
  const spans: number[] = []
  await page.route('**/api/v1/stats/providers**', (route) => {
    const params = new URL(route.request().url()).searchParams
    const days = (Number(params.get('end_at')) - Number(params.get('start_at'))) / 86400000
    spans.push(days)
    return route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.provider,
            provider_id: days === 1 ? 'duplicate-1' : 'duplicate-0',
            provider: 'Same provider',
            upstream_request_count: days === 1 ? 0 : 100,
            upstream_error_count: 0,
            allocated_cost: { amount: '0', known_count: 1, unknown_count: 0 },
            currency: { kind: 'usd', symbol: '$' },
          },
        ],
      },
    })
  })
  await page.goto('/admin/providers')
  const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
  await expect(header.getByRole('status')).toHaveText('3 total')
  await expect(page.getByRole('button', { name: 'Multiple available models 2' })).toHaveCount(0)
  await page.getByRole('button', { name: 'Filters', exact: true }).click()
  const filterPanel = page.getByRole('dialog', { name: 'Filters' })
  await filterPanel.getByRole('button', { name: 'Multiple available models 2' }).click()
  await filterPanel.getByRole('button', { name: 'View results (2)' }).click()
  await expect(filterPanel).toBeHidden()
  await expect(page.getByRole('button', { name: 'Multiple available models 2' })).toHaveAttribute(
    'aria-pressed',
    'true',
  )
  await expect(header.getByRole('status')).toHaveText('2 / 3')
  await page.getByRole('button', { name: 'View', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Sort Protocol ascending' }).click()
  const table = page.getByRole('table', { name: 'Connected AI providers' })
  await expect(table.getByRole('row')).toHaveCount(3)
  const first = table.getByRole('row').nth(1)
  const second = table.getByRole('row').nth(2)
  await expect(first).toContainText('Upstream requests: 0')
  await expect(first).not.toContainText('$0.00')
  await expect(second).toContainText('24h · No upstream data')
  await expect(second).toContainText('$0.00')
  expect(spans.sort((a, b) => a - b)).toEqual([1, 30])
  await page.getByRole('button', { name: 'View', exact: true }).click()
  await page.getByRole('menuitemcheckbox', { name: 'Cost · 30 days' }).click()
  await page.keyboard.press('Escape')
  await expect(first.getByRole('link', { name: '2', exact: true })).toHaveAttribute(
    'href',
    '/admin/providers/duplicate-1?view=models',
  )
  await first.getByRole('link', { name: 'Same provider' }).click()
  await expect(page).toHaveURL(/duplicate-1\?view=connection$/)
  await expect(page.locator('header').getByText('anthropic-messages', { exact: true })).toBeVisible()
})

for (const width of [390, 320]) {
  test(`narrow Provider list is searchable by name and vendor at ${width}px`, async ({ page }) => {
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(listProviders) } }))
    await page.setViewportSize({ width, height: 800 })
    await page.goto('/providers')

    const list = page.locator('.route-mobile-list')
    const search = page.getByRole('textbox', { name: 'Search providers…' })
    await expect(search).toBeVisible()
    const box = (await search.boundingBox())!
    expect(box.x).toBeGreaterThanOrEqual(0)
    expect(box.x + box.width).toBeLessThanOrEqual(width)
    await expect(list.getByText('Zeta Service')).toBeVisible()
    await expect(list.getByText('Alpha Service')).toBeVisible()

    await search.fill('openai-compatible')
    await expect(list).not.toContainText('openai-compatible')
    await list.getByRole('button', { name: 'More actions for Zeta Service' }).click()
    await expect(page.getByRole('menu')).toBeVisible()
    await expect(page).toHaveURL(/providers$/)
    await page.keyboard.press('Escape')
    await search.fill('zeta')
    await expect(list.getByText('Zeta Service')).toBeVisible()
    await expect(list.getByText('Alpha Service')).toHaveCount(0)

    // 技术名不在行内常驻，但搜索仍然能命中。
    await search.fill('openai-codex')
    await expect(list.getByText('Alpha Service')).toBeVisible()
    await expect(list.getByText('Zeta Service')).toHaveCount(0)
    await expect(list.getByText('openai-codex', { exact: true })).toHaveCount(0)

    await search.fill('__missing__')
    await expect(page.getByRole('button', { name: 'Clear search and filters' })).toBeVisible()
    await search.fill('')
    await expect(list.getByText('Zeta Service')).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}

test('Provider comparison keeps wallpaper blur on the table and mobile list', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('stravia-background', 'winter'))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(listProviders) } }))
  await page.goto('/providers')
  await expect(page.locator('[data-slot="data-table-viewport"]')).toHaveCSS('backdrop-filter', 'blur(12px)')
  await page.setViewportSize({ width: 390, height: 844 })
  await expect(page.locator('.route-mobile-list')).toHaveCSS('backdrop-filter', 'blur(12px)')
})

test('Provider list keeps actions near names on wide screens, fills remaining height and hides vendor names', async ({
  page,
}) => {
  const many = Array.from({ length: 40 }, (_, index) => ({
    ...listProviders[0],
    id: `provider-${index}`,
    name: `Provider ${index}`,
  }))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(many) } }))
  await page.setViewportSize({ width: 2560, height: 1440 })
  await page.goto('/providers')
  const table = page.getByRole('table', { name: 'Connected AI providers' })
  await expect(table.getByRole('row').nth(1)).toBeVisible()
  const viewport = page.locator('[data-slot="data-table-viewport"]')
  const container = page.getByRole('main').locator('> div')
  await expect.poll(async () => Math.round((await container.boundingBox())!.width)).toBe(1920)
  const first = table.getByRole('row').nth(1)
  const name = first.getByRole('link', { name: 'Provider 0', exact: true })
  const menu = first.getByRole('button', { name: 'More actions for Provider 0' })
  await expect(name).toBeVisible()
  const start = (await name.boundingBox())!.x
  const end = (await menu.boundingBox())!.x
  expect(end - start).toBeLessThan(1056)
  expect((await page.getByRole('heading', { level: 1 }).boundingBox())!.x).toBeCloseTo(
    (await table.boundingBox())!.x,
    0,
  )
  await name.focus()
  // Inventory and cost links may precede the menu, but focus must not leave the resource.
  for (let step = 0; step < 5; step++) {
    await page.keyboard.press('Tab')
    if (await menu.evaluate((element) => element.matches(':focus'))) break
    await expect(first.getByRole('link').and(page.locator(':focus'))).toBeVisible()
  }
  await expect(menu).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('menu')).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(menu).toBeFocused()
  const bottom = await viewport.evaluate((element) => element.getBoundingClientRect().bottom)
  expect(bottom).toBeGreaterThan(1440 - 120)
  expect(await page.evaluate(() => document.documentElement.scrollHeight <= innerHeight + 1)).toBe(true)
  await expect(table.getByText('openai-codex', { exact: true })).toHaveCount(0)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

for (const [locale, label, action] of [
  ['en-US', 'Disconnected', 'Reauthorize'],
  ['zh-CN', '已断开', '重新授权'],
] as const) {
  test(`OAuth Provider state is a localized recoverable credential state (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(listProviders) } }))
    await page.goto('/providers')
    const row = page.getByRole('row').filter({ hasText: 'Alpha Service' })
    await expect(row.getByText(label)).toBeVisible()
    // 本地化状态只出现一次，原始状态枚举不会额外泄露。
    await expect(row.getByText(label, { exact: true })).toHaveCount(1)
    await expect(row.getByText(/OAuth ·/)).toHaveCount(0)
    await expect(row.getByRole('button', { name: action, exact: true })).toBeVisible()
    // 其余行没有 OAuth 状态，不出现该提示。
    await expect(page.getByRole('row').filter({ hasText: 'Zeta Service' }).getByText(label)).toHaveCount(0)
  })
}

test('disabled credential recovery does not activate the compact provider row', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(listProviders) } }))
  const pending = Promise.withResolvers<void>()
  await page.route('**/api/v1/providers/alpha-provider/test', async (route) => {
    await pending.promise
    await route.fulfill({ json: { data: { status: 'passed', issues: [] } } })
  })
  await page.goto('/admin/providers')
  await page.getByRole('button', { name: 'More actions for Alpha Service' }).click()
  await page.getByRole('menuitem', { name: 'Test connection' }).click()
  const recovery = page.getByRole('button', { name: 'Reauthorize', exact: true })
  try {
    await expect(recovery).toBeDisabled()
    await recovery.click({ force: true })
  } finally {
    pending.resolve()
  }
  await expect(recovery).toBeEnabled()
  await expect(page).toHaveURL('/admin/providers')
  await page.getByText('Disconnected', { exact: true }).filter({ visible: true }).click()
  await expect(page).toHaveURL('/admin/providers/alpha-provider?view=connection')
})

test('Providers empty state shows one primary action centered in the remaining area', async ({ page }) => {
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([]) } }))
  for (const [width, height] of [
    [1440, 900],
    [390, 844],
  ]) {
    await page.setViewportSize({ width, height })
    await page.goto('/providers')
    const action = page.getByRole('button', { name: 'Add your first provider' })
    await expect(action).toBeVisible()
    await expect(page.getByText('A model has nowhere to go until you connect a provider.')).toHaveCount(0)
    await expect(page.getByRole('button', { name: /Add provider/ })).toHaveCount(0)
    const empty = page.locator('[data-slot="empty"]')
    const box = (await empty.boundingBox())!
    const center = box.y + box.height / 2
    expect(center).toBeGreaterThan(height * 0.35)
    expect(center).toBeLessThan(height * 0.65)
  }
})

test('Add provider Sheet keeps one width across both steps and uses a flat proxy row', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/providers')
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await expect(page.getByRole('tab', { name: 'Choose provider' })).toHaveAttribute('aria-selected', 'true')
  // 滑入动画结束后量取（x 稳定在 1440 - 896）。
  await expect.poll(async () => Math.round((await sheet.boundingBox())!.x)).toBe(544)
  const picker = (await sheet.boundingBox())!
  expect(Math.round(picker.width)).toBe(896)
  await page.getByRole('button', { name: /^OpenAI Compatible / }).click()
  await expect(page.getByRole('tab', { name: 'Connection details' })).toHaveAttribute('aria-selected', 'true')
  const configure = (await sheet.boundingBox())!
  expect(Math.round(configure.width)).toBe(896)
  expect(Math.round(configure.x)).toBe(Math.round(picker.x))
  // 代理是草稿的一部分，扁平设置行：没有外框。
  const proxySelect = page.getByRole('combobox', { name: 'Proxy' })
  const proxyRow = page.locator('[data-slot="setting-row"]').filter({ has: proxySelect })
  await expect(proxyRow).toHaveCount(1)
  expect(await proxyRow.evaluate((row) => getComputedStyle(row).borderTopWidth)).toBe('0px')
  await expect(proxySelect).toBeVisible()
  await expect(proxySelect).toContainText('Use system proxy')
})

test('Add provider draft asks before every close path', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/providers')
  const dialog = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  const heading = page.getByRole('heading', { name: 'Connection details' })
  const open = async () => {
    await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
    await page.getByRole('button', { name: /^OpenAI Compatible / }).click()
    await expect(heading).toBeVisible()
  }

  // 没有改动：每个出口直接关闭。
  await open()
  await page.keyboard.press('Escape')
  await expect(heading).toHaveCount(0)
  await expect(dialog).toHaveCount(0)

  // 有草稿：Escape、关闭按钮、取消、返回、切换步骤都先确认。
  await open()
  await page.getByLabel('Base URL', { exact: true }).fill('https://draft.example/v1')
  const paths: Array<[string, () => Promise<void>]> = [
    ['Escape', () => page.keyboard.press('Escape')],
    ['close button', () => page.getByRole('button', { name: 'Close provider setup' }).click()],
    ['Cancel', () => page.getByRole('button', { name: 'Cancel', exact: true }).click()],
    ['Back', () => page.getByRole('button', { name: 'Back', exact: true }).click()],
    ['Choose provider tab', () => page.getByRole('tab', { name: 'Choose provider' }).click()],
  ]
  for (const [name, leave] of paths) {
    await leave()
    await expect(dialog, name).toBeVisible()
    await dialog.getByRole('button', { name: 'Keep editing' }).click()
    await expect(dialog, name).toHaveCount(0)
    await expect(heading, name).toBeVisible()
    await expect(page.getByLabel('Base URL', { exact: true }), name).toHaveValue('https://draft.example/v1')
  }

  // 确认放弃后关闭，重新打开从选择服务开始且草稿已清空。
  await page.keyboard.press('Escape')
  await dialog.getByRole('button', { name: 'Discard changes' }).click()
  await expect(heading).toHaveCount(0)
  await page.getByRole('button', { name: /Add (your first )?provider/ }).click()
  await expect(page.getByRole('tab', { name: 'Choose provider' })).toHaveAttribute('aria-selected', 'true')
  await page.getByRole('button', { name: /^OpenAI Compatible / }).click()
  await expect(page.getByLabel('Base URL', { exact: true })).not.toHaveValue('https://draft.example/v1')
})

const detailTimestamp = '2026-01-01T00:00:00Z'

type DetailProvider = ManagedProvider & { vendor: string; channel: string; configured_credential_fields: string[] }

function detailProvider(id: string, overrides: Partial<DetailProvider> = {}): DetailProvider {
  return {
    id,
    auth_mode: 'apikey',
    cost_basis: 'usage',
    credential_status: 'ok',
    name: `Provider ${id}`,
    vendor: 'openai',
    channel: 'default',
    protocol: 'openai-compatible',
    base_url: 'https://fixture.invalid/v1',
    proxy_mode: 'none',
    vendor_options: {},
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: detailTimestamp,
    updated_at: detailTimestamp,
    ...overrides,
  }
}

async function mockProviderDetail(
  page: Page,
  providers: DetailProvider[],
  options: { updates?: unknown[]; models?: unknown[]; routes?: unknown[]; syncState?: unknown } = {},
) {
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage(options.routes ?? []) } }))
  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers' && request.method() === 'GET') {
      await route.fulfill({ json: { data: routePage(providers) } })
    } else if (/^\/providers\/[^/]+\/models$/.test(path) && request.method() === 'GET') {
      await route.fulfill({ json: { data: { ...routePage(options.models ?? []) } } })
    } else if (path.endsWith('/models/sync-state') && request.method() === 'GET') {
      if (options.syncState) await route.fulfill({ json: { data: options.syncState } })
      else await route.fulfill({ status: 404, json: { error: 'not found' } })
    } else if (/^\/providers\/[^/]+$/.test(path) && request.method() === 'PATCH') {
      options.updates?.push(request.postDataJSON())
      const saved = providers.find((item) => path.endsWith(item.id))
      await route.fulfill({ json: { data: saved } })
    } else {
      await route.fallback()
    }
  })
}

test('Provider connection draft confirms before tab switch, route leave and reload, and Cancel restores saved values', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  const provider = detailProvider('draft-provider', { name: 'Saved name' })
  const updates: unknown[] = []
  await mockProviderDetail(page, [provider], { updates })
  await page.goto('/providers/draft-provider?view=connection')

  const name = page.getByLabel('Connection name')
  const cancel = page.getByRole('button', { name: 'Cancel', exact: true })
  const dialog = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  const tabs = page.getByRole('navigation', { name: 'Provider details' })
  await expect(name).toHaveValue('Saved name')

  // 没有改动：Cancel 不可用，切换页签与刷新都不打扰。
  await expect(cancel).toBeDisabled()
  const cleanUnload = await page.evaluate(() => {
    const event = new Event('beforeunload', { cancelable: true })
    window.dispatchEvent(event)
    return event.defaultPrevented
  })
  expect(cleanUnload).toBe(false)

  await name.fill('Edited name')
  await expect(cancel).toBeEnabled()

  // 刷新：有未保存改动时交给浏览器的原生离开提示。
  const dirtyUnload = await page.evaluate(() => {
    const event = new Event('beforeunload', { cancelable: true })
    window.dispatchEvent(event)
    return event.defaultPrevented
  })
  expect(dirtyUnload).toBe(true)

  // 切换页签。
  await tabs.getByRole('link', { name: 'Linked models' }).click()
  await expect(dialog).toBeVisible()
  await expect(page).toHaveURL(/view=connection/)
  await dialog.getByRole('button', { name: 'Keep editing' }).click()
  await expect(dialog).toBeHidden()
  await expect(name).toHaveValue('Edited name')

  // 路由离开。
  await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Providers' }).click()
  await expect(dialog).toBeVisible()
  await expect(page).toHaveURL(/\/providers\/draft-provider/)
  await dialog.getByRole('button', { name: 'Keep editing' }).click()
  await expect(name).toHaveValue('Edited name')

  // Cancel 同样经过确认，放弃后回到已保存的值。
  await cancel.click()
  await expect(dialog).toBeVisible()
  await dialog.getByRole('button', { name: 'Keep editing' }).click()
  await expect(name).toHaveValue('Edited name')
  await cancel.click()
  await dialog.getByRole('button', { name: 'Discard changes' }).click()
  await expect(name).toHaveValue('Saved name')
  await expect(cancel).toBeDisabled()

  // 代理选择属于草稿：改动后离开同样确认，放弃后不产生任何保存请求。
  const proxySelect = page.getByRole('combobox', { name: 'Proxy' })
  await expect(proxySelect).toContainText('No proxy')
  await proxySelect.click()
  await page.getByRole('option', { name: /Use system proxy/ }).click()
  await expect(proxySelect).toContainText('Use system proxy')
  await expect(cancel).toBeEnabled()
  await tabs.getByRole('link', { name: 'Linked models' }).click()
  await expect(dialog).toBeVisible()
  await dialog.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/view=routes/)
  expect(updates).toEqual([])

  // 放弃后回到连接页：显示已保存的值，切换页签不再确认。
  await tabs.getByRole('link', { name: 'Connection settings' }).click()
  await expect(page.getByRole('combobox', { name: 'Proxy' })).toContainText('No proxy')
  await expect(page.getByLabel('Connection name')).toHaveValue('Saved name')
  await tabs.getByRole('link', { name: 'Linked models' }).click()
  await expect(page).toHaveURL(/view=routes/)
  await expect(dialog).toHaveCount(0)
})

test('Tab keeps the API key and reveal button above wrapped connection actions', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 640 })
  const provider = detailProvider('alpha', { vendor: 'openai-compatible', configured_credential_fields: [] })
  await mockProviderDetail(page, [provider])
  await page.goto('/providers/alpha?view=connection')
  const key = page.getByLabel('API key', { exact: true })
  const reveal = page.getByRole('button', { name: 'Show secret' })
  const actions = page.locator('[data-editor-actions]')
  await expect(key).toBeVisible()
  await page.getByLabel('Connection name').focus()
  await page.keyboard.press('Tab')
  await expect(page.getByLabel('Base URL')).toBeFocused()
  for (const control of [key, reveal]) {
    await page.keyboard.press('Tab')
    if (await page.locator('[data-slot="field-hint"]:focus').count()) await page.keyboard.press('Tab')
    await expect(control).toBeFocused()
    const field = (await control.boundingBox())!
    const bar = (await actions.boundingBox())!
    expect(field.y + field.height).toBeLessThanOrEqual(bar.y)
    expect(
      await control.evaluate((el) => {
        const { x, y, width, height } = el.getBoundingClientRect()
        return el.contains(document.elementFromPoint(x + width / 2, y + height / 2))
      }),
    ).toBe(true)
  }
})

for (const outcome of ['committed', 'unknown'] as const) {
  test(`Provider connection ${outcome} replaces the cached draft only after a verified read`, async ({ page }) => {
    const provider = detailProvider('actions', {
      vendor: 'openai-compatible',
      configured_credential_fields: ['apiKey'],
    })
    await mockProviderDetail(page, [provider])
    let writes = 0
    const gate = Promise.withResolvers<void>()
    let reads = 0
    await page.route('**/api/v1/providers', async (route) => {
      reads++
      if (writes) await gate.promise
      return route.fulfill({ json: { data: routePage([writes ? { ...provider, name: 'Verified value' } : provider]) } })
    })
    await page.route('**/api/v1/providers/actions', (route) => {
      if (route.request().method() !== 'PATCH') return route.fallback()
      writes++
      return route.fulfill({
        status: 500,
        json: { code: 'INTERNAL_ERROR', commit_state: outcome, message: 'Failed', retryable: false },
      })
    })
    await page.goto('/providers/actions?view=connection')
    const name = page.getByLabel('Connection name')
    await name.fill('New value')
    const before = reads
    const save = page.getByRole('button', { name: 'Save connection' })
    await save.click()
    await expect.poll(() => reads).toBeGreaterThan(before)
    await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
    await expect(name).toHaveValue('New value')
    await expect(save).toBeDisabled()
    gate.resolve()
    await expect(name).toHaveValue('Verified value')
    await expect(name).toBeEnabled()
    await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
    expect(writes).toBe(1)
  })
}

test('Provider connection preserves an unsaved OAuth draft when ordinary polling fails and recovers', async ({
  page,
}) => {
  await page.clock.install()
  const provider = detailProvider('poll-draft', {
    vendor: 'openai-codex',
    channel: 'codex',
    protocol: 'open-responses',
    auth_mode: 'oauth',
    configured_credential_fields: [],
  })
  await mockProviderDetail(page, [provider])
  let fail = false
  let writes = 0
  let cancellations = 0
  await page.route('**/api/v1/providers', (route) =>
    fail
      ? route.fulfill({ status: 500, json: { error: 'Polling unavailable' } })
      : route.fulfill({ json: { data: routePage([provider]) } }),
  )
  await page.route('**/api/v1/providers/poll-draft**', (route) => {
    if (route.request().method() === 'PATCH') writes++
    return route.fallback()
  })
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/cancel', (route) => {
    cancellations++
    return route.fulfill({ status: 204 })
  })
  await page.goto('/providers/poll-draft?view=connection')
  const name = page.getByLabel('Connection name')
  await name.fill('Unsaved draft')
  const popup = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in again' }).click()
  await (await popup).close()
  const pending = page.getByText('Waiting for authorization…')
  await expect(pending).toBeVisible()
  fail = true
  await page.clock.fastForward(16000)
  const failure = page.getByRole('alert').filter({ hasText: 'Providers could not be loaded.' })
  await expect(failure).toBeVisible()
  await expect(name).toBeEnabled()
  fail = false
  await page.clock.fastForward(16000)
  await expect(failure).toHaveCount(0)
  await expect(name).toHaveValue('Unsaved draft')
  await expect(pending).toBeVisible()
  await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeEnabled()
  expect(cancellations).toBe(0)
  expect(writes).toBe(0)
})

for (const outcome of ['committed', 'unknown'] as const) {
  test(`Provider connection ${outcome} verification survives leaving the detail route`, async ({ page }) => {
    const provider = detailProvider('route-return', {
      vendor: 'openai-compatible',
      configured_credential_fields: ['apiKey'],
    })
    await mockProviderDetail(page, [provider])
    let writes = 0
    let recover = false
    await page.route('**/api/v1/providers', (route) => {
      if (!writes) return route.fulfill({ json: { data: routePage([provider]) } })
      if (!recover) return route.fulfill({ status: 500, json: { error: 'Cannot verify' } })
      return route.fulfill({
        json: { data: routePage([{ ...provider, name: 'After recovery', base_url: 'https://verified.example/v1' }]) },
      })
    })
    await page.route('**/api/v1/providers/route-return', (route) => {
      expect(route.request().method()).toBe('PATCH')
      writes++
      return route.fulfill({
        status: 500,
        json: { code: 'INTERNAL_ERROR', message: 'Failed', commit_state: outcome, retryable: false },
      })
    })
    const name = page.getByLabel('Connection name')
    const save = page.getByRole('button', { name: 'Save connection' })
    const failure = page.getByRole('alert').filter({ hasText: 'Providers could not be loaded.' })
    await page.goto('/providers/route-return?view=connection')
    await name.fill('Draft')
    await save.click()
    await expect(page.getByText('Reload to check the connection before making more changes.')).toBeVisible()
    await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Providers' }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
    await expect(page).toHaveURL(/\/providers$/)
    await expect(name).toHaveCount(0)
    await page.goBack()
    await expect(page).toHaveURL(/route-return\?view=connection/)
    await expect(name).toBeDisabled()
    await expect(save).toBeDisabled()
    const retry = failure.getByRole('button', { name: 'Retry' })
    await expect(retry).toBeEnabled()
    recover = true
    await retry.click()
    await expect(name).toHaveValue('After recovery')
    await expect(page.getByLabel('Base URL', { exact: true })).toHaveValue('https://verified.example/v1')
    await expect(name).toBeEnabled()
    await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
    expect(writes).toBe(1)
  })
}

test('Provider connection rename preserves a pending OAuth session through completion', async ({ page }) => {
  const provider = detailProvider('rename-oauth', {
    vendor: 'openai-codex',
    channel: 'codex',
    protocol: 'open-responses',
    auth_mode: 'oauth',
    configured_credential_fields: [],
  })
  await mockProviderDetail(page, [provider])
  let ready = false
  let cancellations = 0
  let renames = 0
  const bound: string[] = []
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/status', (route) =>
    ready ? route.fulfill({ json: { data: { status: 'ready', expires_in: 600 } } }) : route.fallback(),
  )
  await page.route('**/api/v1/oauth/sessions/oauth-session-1/cancel', (route) => {
    cancellations++
    return route.fulfill({ status: 204 })
  })
  await page.route('**/api/v1/providers/rename-oauth', (route) => {
    expect(route.request().method()).toBe('PATCH')
    const input = route.request().postDataJSON()
    expect(input.name).toBe('Renamed account')
    renames++
    provider.name = input.name
    return route.fulfill({ json: { data: provider } })
  })
  await page.route('**/api/v1/providers/rename-oauth/oauth', (route) => {
    const { session_id } = route.request().postDataJSON()
    bound.push(session_id)
    return route.fulfill({
      json: { data: { provider, session_id, provider_id: provider.id, commit_state: 'committed' } },
    })
  })
  await page.goto('/providers/rename-oauth?view=connection')
  const popup = page.waitForEvent('popup')
  await page.getByRole('button', { name: 'Sign in again' }).click()
  await (await popup).close()
  const pending = page.getByText('Waiting for authorization…')
  await expect(pending).toBeVisible()
  await page.getByLabel('Connection name').fill('Renamed account')
  const save = page.getByRole('button', { name: 'Save connection' })
  await save.click()
  await expect(page.getByText('Connection settings saved.', { exact: true })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Renamed account' })).toBeVisible()
  await expect(pending).toBeVisible()
  expect(renames).toBe(1)
  expect(cancellations).toBe(0)
  ready = true
  await expect(page.getByText('Authorization complete', { exact: true })).toBeVisible()
  await save.click()
  await expect.poll(() => bound).toEqual(['oauth-session-1'])
  await expect(page.getByRole('button', { name: 'Sign in again' })).toBeEnabled()
  expect(cancellations).toBe(0)
})

test('Provider connection stale remount waits for a fresh snapshot and replaces every saved field', async ({
  page,
}) => {
  const provider = detailProvider('stale-form', {
    vendor: 'openai-compatible',
    configured_credential_fields: ['apiKey'],
  })
  await mockProviderDetail(page, [provider])
  let writes = 0
  let recovering = false
  const gate = Promise.withResolvers<void>()
  await page.route('**/api/v1/providers', async (route) => {
    if (!writes) return route.fulfill({ json: { data: routePage([provider]) } })
    if (!recovering) return route.fulfill({ status: 500, json: { error: 'List unavailable' } })
    await gate.promise
    return route.fulfill({
      json: {
        data: routePage([
          { ...provider, name: 'Server value', base_url: 'https://new.example/v1', proxy_mode: 'system' },
        ]),
      },
    })
  })
  await page.route('**/api/v1/providers/stale-form', (route) => {
    expect(route.request().method()).toBe('PATCH')
    writes++
    return route.fulfill({
      status: 500,
      json: { code: 'OPERATION_COMMITTED', message: 'Saved', commit_state: 'committed', retryable: false },
    })
  })
  await page.goto('/providers/stale-form?view=connection')
  const name = page.getByLabel('Connection name')
  const save = page.getByRole('button', { name: 'Save connection' })
  await name.fill('Submitted')
  await save.click()
  const failure = page.getByRole('alert').filter({ hasText: 'Providers could not be loaded.' })
  await expect(failure).toContainText('Request failed')
  await expect(page.getByText('Reload to check the connection before making more changes.')).toBeVisible()
  const tabs = page.getByRole('navigation', { name: 'Provider details' })
  await tabs.getByRole('link', { name: 'Linked models' }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/view=routes/)
  await tabs.getByRole('link', { name: 'Connection settings' }).click()
  await expect(name).toBeDisabled()
  await expect(save).toBeDisabled()
  recovering = true
  await failure.getByRole('button', { name: 'Retry' }).click()
  await expect(name).toBeDisabled()
  await expect(save).toBeDisabled()
  gate.resolve()
  await expect(name).toHaveValue('Server value')
  await expect(page.getByLabel('Base URL', { exact: true })).toHaveValue('https://new.example/v1')
  await expect(page.getByRole('combobox', { name: 'Proxy' })).toContainText('Use system proxy')
  await expect(name).toBeEnabled()
  await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
  expect(writes).toBe(1)
})

test('Provider connection actions stay in view and lock while saving, and a saved draft leaves without confirmation', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 500 })
  const provider = detailProvider('lock-provider', {
    vendor: 'openai-compatible',
    configured_credential_fields: ['apiKey'],
  })
  const { promise: gate, resolve: release } = Promise.withResolvers<void>()
  const updates: unknown[] = []
  await mockProviderDetail(page, [provider])
  await page.route('**/api/v1/providers/lock-provider', async (route) => {
    if (route.request().method() !== 'PATCH') return route.fallback()
    updates.push(route.request().postDataJSON())
    await gate
    await route.fulfill({ json: { data: { ...provider, name: 'Saved once' } } })
  })
  await page.goto('/providers/lock-provider?view=connection')
  const name = page.getByLabel('Connection name')
  const save = page.getByRole('button', { name: 'Save connection' })
  const cancel = page.getByRole('button', { name: 'Cancel', exact: true })
  await name.fill('Saved once')

  // 固定操作区在视口内，取消在前、保存在后。
  const [cancelBox, saveBox] = [(await cancel.boundingBox())!, (await save.boundingBox())!]
  expect(saveBox.y + saveBox.height).toBeLessThanOrEqual(500)
  expect(cancelBox.x).toBeLessThan(saveBox.x)

  await save.click()
  await expect(name).toBeDisabled()
  await expect(cancel).toBeDisabled()
  await expect(save).toBeDisabled()
  // 保存中路由离开被锁定，且不弹出确认。
  await page.getByRole('navigation', { name: 'Provider details' }).getByRole('link', { name: 'Linked models' }).click()
  await expect(page).toHaveURL(/view=connection/)
  await expect(page.getByRole('alertdialog')).toHaveCount(0)
  release()
  await expect(name).toBeEnabled()
  expect(updates).toHaveLength(1)

  // 保存成功后草稿即为基线：离开不再确认。
  await page.getByRole('navigation', { name: 'Provider details' }).getByRole('link', { name: 'Linked models' }).click()
  await expect(page).toHaveURL(/view=routes/)
  await expect(page.getByRole('alertdialog')).toHaveCount(0)
})

test('Provider connection form centers the fields and optional status as one group', async ({ page }) => {
  await page.setViewportSize({ width: 2560, height: 1440 })
  const withStatus = detailProvider('status-provider', {
    vendor: 'openai-compatible',
    configured_credential_fields: [],
    credential_status: 'invalid',
    credential_invalid_at: '2026-10-01T10:00:00Z',
    allowance_suspension: { suspended_at: '2026-09-01T12:00:00Z', triggered_keys: ['weekly'], earliest_reset_at: null },
  })
  const clean = detailProvider('clean-provider')
  await mockProviderDetail(page, [withStatus, clean], {
    syncState: {
      automatic_sync: true,
      in_progress: false,
      pause_reason: null,
      has_successful_sync: true,
      last_check: {
        checked_at: '2026-10-12T10:00:00.000Z',
        source: 'manual_sync',
        record_id: 'record',
        added: 2,
        missing: 0,
        restored: 0,
        deprecated: 0,
        deprecation_cleared: 0,
        specification_updated: 0,
        outcome: 'success',
        error: null,
      },
    },
  })

  await page.goto('/providers/status-provider?view=connection')
  const form = page.locator('form').filter({ has: page.getByRole('button', { name: 'Save connection' }) })
  const controls = [
    page.getByLabel('Connection name'),
    page.getByLabel('Base URL'),
    page.locator('[data-slot="input-group"]').filter({ has: page.getByLabel('API key', { exact: true }) }),
  ]
  const labelBox = (await page.locator('label[for="provider-name"]').boundingBox())!
  const boxes = await Promise.all(controls.map(async (control) => (await control.boundingBox())!))
  const formBox = (await form.boundingBox())!
  const [nameBox, baseUrlBox, apiKeyBox] = boxes
  expect(formBox.width).toBeLessThanOrEqual(48 * 16 + 1)
  // 名称（16rem）与地址同一行：名称靠列左缘，地址占余下宽度并到列右缘；密钥是长值，独占整行。
  expect(Math.abs(nameBox.x - formBox.x)).toBeLessThanOrEqual(1)
  expect(Math.abs(nameBox.width - 16 * 16)).toBeLessThanOrEqual(2)
  expect(Math.abs(baseUrlBox.y - nameBox.y)).toBeLessThanOrEqual(1)
  expect(baseUrlBox.x).toBeGreaterThanOrEqual(nameBox.x + nameBox.width)
  expect(Math.abs(baseUrlBox.x + baseUrlBox.width - (formBox.x + formBox.width))).toBeLessThanOrEqual(1)
  expect(Math.abs(apiKeyBox.x - formBox.x)).toBeLessThanOrEqual(1)
  expect(Math.abs(apiKeyBox.width - formBox.width)).toBeLessThanOrEqual(1)
  expect(apiKeyBox.y).toBeGreaterThanOrEqual(nameBox.y + nameBox.height)
  expect(labelBox.y + labelBox.height).toBeLessThanOrEqual(nameBox.y)
  // 说明只进问号：复述 label 的说明省略，真正的数据流向说明保留在问号里。
  const apiKeyField = page.locator('[data-slot="field"]').filter({ has: page.getByLabel('API key', { exact: true }) })
  await expect(apiKeyField.locator('[data-slot="field-hint"]')).toHaveCount(1)
  await expect(page.getByText('Credential sent to the configured endpoint.')).toBeHidden()
  await apiKeyField.locator('[data-slot="field-hint"]').hover()
  await expect(page.locator('[data-slot="tooltip-content"]').first()).toContainText(
    'Credential sent to the configured endpoint.',
  )
  const proxyRow = page
    .locator('[data-slot="setting-row"]')
    .filter({ has: page.getByRole('combobox', { name: 'Proxy' }) })
  // 代理数据流向是常驻 Description，不再进问号。
  await expect(proxyRow).toContainText('Choose how requests to this service route outbound traffic.')
  await expect(proxyRow.locator('[data-slot="field-hint"]')).toHaveCount(0)

  // 辅助栏：只含真实状态，位于表单右侧、与表单顶部对齐。
  const aside = page.getByRole('complementary', { name: 'Connection status' })
  await expect(aside).toBeVisible()
  await expect(aside).toContainText('Rejected by the provider since')
  await expect(aside).toContainText('Paused since')
  await expect(aside).toContainText('weekly')
  await expect(aside).toContainText('Last model sync')
  const asideBox = (await aside.boundingBox())!
  const route = (await page.locator('.route-page').boundingBox())!
  expect(formBox.width).toBeGreaterThan(asideBox.width)
  expect(asideBox.x).toBeGreaterThan(formBox.x + formBox.width)
  expect(Math.abs(formBox.x - route.x - (route.x + route.width - asideBox.x - asideBox.width))).toBeLessThanOrEqual(1)
  expect(Math.abs(asideBox.y - formBox.y)).toBeLessThanOrEqual(40)

  // 没有任何真实状态时不显示辅助栏。
  await page.route('**/api/v1/providers/clean-provider/models/sync-state', (route) =>
    route.fulfill({ status: 404, json: { error: 'not found' } }),
  )
  await page.goto('/providers/clean-provider?view=connection')
  await expect(page.getByRole('button', { name: 'Save connection' })).toBeVisible()
  await expect(page.getByRole('complementary', { name: 'Connection status' })).toHaveCount(0)
  const cleanForm = (await form.boundingBox())!
  expect(cleanForm.width).toBeLessThanOrEqual(48 * 16 + 1)
  expect(Math.abs(cleanForm.x - route.x - (route.x + route.width - cleanForm.x - cleanForm.width))).toBeLessThanOrEqual(
    1,
  )
})

test('Provider connection form no longer carries a cost basis section', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await mockProviderDetail(page, [detailProvider('no-cost-section-provider')])
  await page.goto('/providers/no-cost-section-provider?view=connection')

  const form = page.locator('form').filter({ has: page.getByRole('button', { name: 'Save connection' }) })
  await expect(form.locator(':scope > section')).toHaveCount(2)
  await expect(form.getByRole('heading', { name: 'Cost basis' })).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Mode', exact: true })).toHaveCount(0)
})

test('Provider upstream model table fills the 120rem container at 2560', async ({ page }) => {
  await page.setViewportSize({ width: 2560, height: 1440 })
  const provider = detailProvider('wide-provider')
  await mockProviderDetail(page, [provider], {
    models: [
      {
        id: 'wide-model',
        name: 'Wide Model',
        available: true,
        source_kind: 'discovered',
        snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
        selection_policy: 'auto',
        specification: { limit: { context: 128000 }, modalities: null },
        revision: 1,
      },
    ],
  })
  await page.goto('/providers/wide-provider?view=models')
  const table = page.getByRole('table', { name: 'Models from this provider' })
  await expect(table).toBeVisible()
  const container = page.locator('.route-page')
  const tableBox = (await table.boundingBox())!
  const containerBox = (await container.boundingBox())!
  const header = (await container
    .locator('header')
    .filter({ has: page.getByRole('heading', { level: 1 }) })
    .boundingBox())!
  const tabs = (await page.getByRole('navigation', { name: 'Provider details' }).boundingBox())!
  expect(header.width).toBeLessThan(tableBox.width)
  expect(header.x + header.width / 2).toBeCloseTo(tableBox.x + tableBox.width / 2, 0)
  expect(tabs.x).toBeCloseTo(header.x, 0)
  expect(containerBox.width).toBeLessThanOrEqual(1920 + 1)
  expect(Math.abs(tableBox.width - containerBox.width)).toBeLessThanOrEqual(2)
  expect(tableBox.width).toBeGreaterThanOrEqual(1900)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

const compactModel = (id: string, name: string, specification: Record<string, unknown>) => ({
  id,
  name,
  available: true,
  source_kind: 'discovered',
  snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
  selection_policy: 'auto',
  specification,
  revision: 1,
})

test('missing purposes require a declaration, skip batch binding and retry only the binding', async ({ page }) => {
  const provider = detailProvider('declaration')
  const modalities = { input: ['image'], output: ['audio'] }
  const model = { ...compactModel('unset', 'Unset', { modalities }), route_purposes: [] as string[] }
  await mockProviderDetail(page, [provider], { models: [model] })
  const writes: unknown[] = []
  await page.route('**/api/v1/providers/declaration/model*', async (route) => {
    if (!new URL(route.request().url()).pathname.endsWith('/model')) return route.fallback()
    if (route.request().method() === 'PATCH') {
      writes.push(route.request().postDataJSON())
      if (writes.length > 1) model.route_purposes = ['inference']
    }
    await route.fulfill({ json: { data: { ...model, metadata: { modalities, features: ['vision'] } } } })
  })
  await page.route('**/api/v1/models/actions/bind', async (route) => {
    writes.push(route.request().postDataJSON())
    if (writes.length === 3) return route.fulfill({ status: 409, json: { error: 'Conflict' } })
    await route.fulfill({ json: { data: { model_id: model.id } } })
  })
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto(`/providers/${provider.id}?view=models`)
  await expect(page.getByRole('link', { name: 'Unset unset' }).getByText('Purpose needed')).toBeVisible()
  for (const width of [1600, 390]) {
    await page.setViewportSize({ width, height: 900 })
    const cell = page.getByRole('button', { name: 'Modalities unset' })
    for (const name of ['Input', 'Output']) {
      const label = cell.getByText(name, { exact: true })
      await expect(label).toBeVisible()
      expect(await label.evaluate((el) => el.clientHeight <= parseFloat(getComputedStyle(el).lineHeight) + 1)).toBe(
        true,
      )
    }
  }
  await page.getByRole('button', { name: 'Batch bind', exact: true }).click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toContainText('Models skipped because no purpose is set: 1.')
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Bind unset to a model' }).click()
  await expect(dialog.getByRole('button', { name: 'Save and bind' })).toBeDisabled()
  await expect(dialog.getByRole('checkbox', { name: 'Web search' })).toHaveCount(0)
  await dialog.getByRole('button', { name: 'Chat only' }).click()
  const routeId = dialog.getByRole('textbox', { name: 'New model ID' })
  await routeId.fill('custom-route')
  const image = dialog.getByRole('checkbox', { name: 'Image Generation' })
  await image.check()
  await expect(routeId).toHaveValue('custom-route')
  expect(writes).toEqual([])
  await dialog.getByRole('button', { name: 'Save and bind' }).click()
  await expect(dialog).toContainText('Purposes saved, but this channel cannot bind the selected purpose.')
  await image.uncheck()
  await expect(routeId).toHaveValue('custom-route')
  await dialog.getByRole('button', { name: 'Save and bind' }).click()
  await expect(dialog).toContainText('Purposes saved, but binding failed.')
  await dialog.getByRole('button', { name: 'Retry' }).click()
  await expect(dialog).toBeHidden()
  const bind = {
    backend_kind: 'provider',
    provider_id: provider.id,
    model: model.id,
    purpose: 'inference',
    route_id: 'custom-route',
  }
  expect(writes).toEqual([
    {
      model_id: model.id,
      revision: 1,
      changes: { operations: ['infer', 'image_generation'], 'modalities.output': ['audio', 'text', 'image'] },
    },
    { model_id: model.id, revision: 1, changes: { operations: ['infer'], 'modalities.output': ['audio', 'text'] } },
    bind,
    bind,
  ])
})

test('batch binding skips refresh on rejection and refreshes after navigating during retry', async ({ page }) => {
  const provider = detailProvider('batch-navigation')
  await mockProviderDetail(page, [provider], {
    models: ['first', 'second'].map((id) => ({ ...compactModel(id, id, {}), route_purposes: ['inference'] })),
  })
  let loads = 0
  await page.route('**/api/v1/models', (route) => {
    loads++
    return route.fulfill({ json: { data: routePage([]) } })
  })
  const attempts: string[][] = []
  const started = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  await page.route('**/api/v1/models/actions/bind-batch', async (route) => {
    const { items } = route.request().postDataJSON()
    attempts.push(items.map((item: { model: string }) => item.model))
    if (attempts.length === 1)
      return route.fulfill({ status: 409, json: { error: 'Batch rejected', commit_state: 'none' } })
    started.resolve()
    await release.promise
    await route.fulfill({ status: 204 })
  })
  await page.goto(`/admin/providers/${provider.id}?view=connection`)
  await page.getByRole('link', { name: 'Upstream models', exact: true }).click()
  await page.getByRole('button', { name: 'Batch bind', exact: true }).click()
  const dialog = page.getByRole('dialog', { name: 'Batch bind' })
  await dialog.getByRole('button', { name: 'Select all', exact: true }).click()
  const baseline = loads
  await dialog.getByRole('button', { name: 'Bind (2)' }).click()
  await expect(dialog.getByRole('button', { name: 'Retry (2)' })).toBeEnabled()
  expect(loads).toBe(baseline)
  try {
    await dialog.getByRole('button', { name: 'Retry (2)' }).click()
    await started.promise
    await page.goBack()
    await expect(page).toHaveURL(/view=connection/)
    await expect(dialog).toBeHidden()
    const refresh = page.waitForResponse('**/api/v1/models')
    release.resolve()
    await refresh
    expect(attempts).toEqual([
      ['first', 'second'],
      ['first', 'second'],
    ])
  } finally {
    release.resolve()
  }
})

for (const failedAt of ['server', 'client'] as const) {
  test(`batch binding closes and warns when the ${failedAt} refresh fails after commit`, async ({ page }) => {
    const provider = detailProvider('batch-refresh')
    await mockProviderDetail(page, [provider], {
      models: [{ ...compactModel('first', 'first', {}), route_purposes: ['inference'] }],
    })
    let writes = 0
    let refreshed = false
    await page.route('**/api/v1/models', (route) => {
      if (writes) {
        refreshed = true
        if (failedAt === 'client') return route.fulfill({ status: 500, json: { error: 'Failed to load models' } })
      }
      return route.fulfill({ json: { data: routePage([]) } })
    })
    await page.route('**/api/v1/models/actions/bind-batch', (route) => {
      writes++
      return failedAt === 'server'
        ? route.fulfill({
            status: 500,
            json: {
              code: 'BATCH_BIND_REFRESH_FAILED',
              message: 'Bindings saved',
              commit_state: 'committed',
              retryable: false,
            },
          })
        : route.fulfill({ status: 204 })
    })
    await page.goto(`/admin/providers/${provider.id}?view=models`)
    await page.getByRole('button', { name: 'Batch bind', exact: true }).click()
    const dialog = page.getByRole('dialog', { name: 'Batch bind' })
    await dialog.getByRole('checkbox').click()
    await dialog.getByRole('button', { name: 'Bind (1)' }).click()
    await expect(dialog).toBeHidden()
    await expect(page.locator('[data-sonner-toast]')).toContainText(
      'Bindings saved, but the model list could not refresh',
    )
    expect(refreshed).toBe(true)
    expect(writes).toBe(1)
  })
}

for (const failure of [400, 409, 500, 'network'] as const) {
  test(`batch binding reports ${failure} after leaving and blocks stale submissions on return`, async ({ page }) => {
    const provider = detailProvider('batch-in-flight')
    await mockProviderDetail(page, [provider], {
      models: [{ ...compactModel('first', 'first', {}), route_purposes: ['inference'] }],
    })
    const started = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    await page.route('**/api/v1/models/actions/bind-batch', async (route) => {
      started.resolve()
      await release.promise
      if (failure === 'network') return route.abort('failed')
      await route.fulfill({ status: failure, json: { error: 'Rejected after leaving' } })
    })
    await page.goto(`/admin/providers/${provider.id}?view=connection`)
    const models = page.getByRole('link', { name: 'Upstream models', exact: true })
    await models.click()
    const open = page.getByRole('button', { name: 'Batch bind', exact: true })
    await open.click()
    const dialog = page.getByRole('dialog', { name: 'Batch bind' })
    await dialog.getByRole('checkbox').click()
    try {
      await dialog.getByRole('button', { name: 'Bind (1)' }).click()
      await started.promise
      await page.goBack()
      await expect(page).toHaveURL(/view=connection/)
      await expect(dialog).toBeHidden()
      await models.click()
      await expect(open).toBeDisabled()
    } finally {
      release.resolve()
    }
    await expect(page.locator('[data-sonner-toast]')).toContainText('Request failed')
    await expect(page.locator('[data-sonner-toast]')).not.toContainText('Rejected after leaving')
    await expect(open).toBeEnabled()
    await expect(dialog).toBeHidden()
  })
}

test('narrow batch binding retains all selections and highlights the rejected item', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  const provider = detailProvider('batch-account')
  await mockProviderDetail(page, [provider], {
    models: ['fresh-a', 'fresh-b'].map((id) => ({ ...compactModel(id, id, {}), route_purposes: ['inference'] })),
  })
  const attempts: string[][] = []
  await page.route('**/api/v1/models/actions/bind-batch', async (route) => {
    const { items } = route.request().postDataJSON()
    for (const item of items) expect(item.provider_id).toBe(provider.id)
    attempts.push(items.map((item: { model: string }) => item.model))
    if (attempts.length === 1) {
      await route.fulfill({
        status: 409,
        json: { code: 'ROUTE_BIND_FAILED', error: 'Fixture conflict', params: { item_index: 1 } },
      })
    } else {
      await route.fulfill({ status: 204 })
    }
  })
  await page.goto(`/providers/${provider.id}?view=models`)
  await expect(page.getByRole('button', { name: '将 fresh-a 绑定到模型' })).toHaveText('绑定模型')
  await page.getByRole('button', { name: '批量绑定' }).click()
  const dialog = page.getByRole('dialog', { name: '批量绑定' })
  await dialog.getByRole('button', { name: '全选', exact: true }).click()
  await expect(dialog.getByRole('checkbox', { checked: true })).toHaveCount(2)
  await dialog.getByRole('button', { name: /绑定.*2/ }).click()
  await expect(dialog).toContainText('请求失败')
  await expect(dialog).toContainText('本次未保存任何绑定')
  await expect(dialog.getByRole('checkbox', { checked: true })).toHaveCount(2)
  const rejected = dialog.getByRole('checkbox', { name: /fresh-b/ })
  await expect(rejected).toBeFocused()
  await expect(rejected).toHaveAttribute('aria-invalid', 'true')
  await expect(rejected).toHaveAccessibleDescription(/请求失败/)
  await expect(dialog.getByRole('alert')).toHaveCount(1)
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  await page.screenshot({ path: test.info().outputPath('batch-rejected-mobile.png'), animations: 'disabled' })
  await dialog.getByRole('button', { name: /重试/ }).click()
  await expect(dialog).toBeHidden()
  expect(attempts).toEqual([
    ['fresh-a', 'fresh-b'],
    ['fresh-a', 'fresh-b'],
  ])
})

for (const width of [390, 320]) {
  test(`narrow upstream model rows are compact labelled facts with visible editors (${width}px)`, async ({ page }) => {
    await page.setViewportSize({ width, height: 844 })
    const provider = detailProvider('mobile-provider')
    await mockProviderDetail(page, [provider], {
      models: [
        compactModel('mobile-a', 'Mobile A', {
          limit: { context: 128000 },
          modalities: { input: ['text', 'image'], output: ['text'] },
          reasoning_efforts: ['low', 'medium', 'high'],
        }),
        compactModel('mobile-b', 'Mobile B', { limit: null, modalities: null }),
      ],
    })
    await page.goto('/providers/mobile-provider?view=models')
    const row = page.locator('article').filter({ hasText: 'mobile-a' })
    await expect(row).toBeVisible()
    const box = (await row.boundingBox())!
    // 现状约 304px；紧凑行显著更矮。
    expect(box.height).toBeLessThan(width === 390 ? 240 : 290)

    // 带标签的 dl：每个事实都有可见的名称。
    const labels = row.locator('dt:not(.sr-only)')
    await expect(labels).toHaveText([
      'Context',
      'Request limit',
      'Max output',
      'Modalities',
      'Reasoning effort',
      'Status',
    ])

    // 五类单元格的编辑入口都可见且在视口内。
    for (const name of [
      'Context tokens mobile-a',
      'Max output tokens mobile-a',
      'Modalities mobile-a',
      'Reasoning effort mobile-a',
      'Availability when adding models mobile-a',
    ]) {
      const trigger = row.getByRole('button', { name, exact: true })
      await expect(trigger).toBeVisible()
      const triggerBox = (await trigger.boundingBox())!
      expect(triggerBox.x).toBeGreaterThanOrEqual(0)
      expect(triggerBox.x + triggerBox.width).toBeLessThanOrEqual(width)
      expect(triggerBox.height).toBeGreaterThanOrEqual(24)
    }
    await row.getByRole('button', { name: 'Context tokens mobile-a', exact: true }).click()
    await expect(page.getByRole('dialog').getByRole('spinbutton')).toBeVisible()
    await page.keyboard.press('Escape')

    // 搜索栏不是数据行，首条模型仍有上圆角。关闭编辑器恢复滚动时，在同一帧量取行内位置。
    const identity = row.getByRole('link', { name: /Mobile A/ })
    const action = row.getByRole('button', { name: 'Bind mobile-a to a model', exact: true })
    await expect(action).toBeVisible()
    const [nameBottom, actionTop] = await identity.or(action).evaluateAll(([name, button]) => {
      return [name.getBoundingClientRect().bottom, button.getBoundingClientRect().top]
    })
    expect(actionTop).toBeLessThan(nameBottom)
    await expect(row).not.toHaveCSS('border-top-left-radius', '0px')
    await expect(row).toHaveCSS('border-bottom-left-radius', '0px')
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
    await row.getByText('Request limit', { exact: true }).click()
    await expect(page).toHaveURL(/view=models&model=mobile-a/)
  })
}

test('Linked models list labels both identities and only collapses an upstream ID identical to the client ID', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  const provider = detailProvider('linked-provider')
  const route = (id: string, modelId: string, displayName: string, upstream: string, priority: number) => ({
    id,
    model_id: modelId,
    display_name: displayName,
    balance: 'priority',
    target_provider: provider.id,
    target_model: upstream,
    is_enabled: true,
    created_at: detailTimestamp,
    targets: [
      {
        id: `target-${id}`,
        model_id: id,
        backend_kind: 'provider',
        provider_id: provider.id,
        model: upstream,
        weight: 100,
        priority,
        created_at: detailTimestamp,
      },
    ],
  })
  await mockProviderDetail(page, [provider], {
    routes: [route('r-different', 'coding', 'Coding', 'gpt-5.4', 1), route('r-same', 'gpt-5.4', '', 'gpt-5.4', 2)],
  })
  await page.goto('/providers/linked-provider?view=routes')
  const list = page.getByRole('table', { name: 'Linked models' })
  await expect(list.getByRole('columnheader')).toHaveText(['Client model', 'Upstream model', 'Priority'])
  const different = list.getByRole('row').filter({ hasText: 'Coding' })
  await expect(different.getByRole('cell')).toHaveCount(3)
  await expect(different.getByRole('cell').nth(0)).toContainText('coding')
  await expect(different.getByRole('cell').nth(1)).toContainText('gpt-5.4')
  await expect(different.getByRole('cell').nth(2)).toContainText('1')
  const same = list.getByRole('row').filter({ hasText: 'Same ID' })
  await expect(same.getByRole('cell').nth(0)).toContainText('gpt-5.4')
  await expect(same.getByRole('cell').nth(1)).toContainText('Same ID')
  await expect(page.getByText('These models send requests to this provider')).toHaveCount(0)

  // 优先级紧挨着标识列，而不是被推到容器边缘。
  const [clientHeader, priorityHeader] = await Promise.all([
    list.getByRole('columnheader', { name: 'Client model' }).boundingBox(),
    list.getByRole('columnheader', { name: 'Priority' }).boundingBox(),
  ])
  expect(priorityHeader!.x - clientHeader!.x).toBeLessThan(900)

  // 窄屏：三个值各自带标签，没有表头也能读懂。
  await page.setViewportSize({ width: 390, height: 844 })
  const narrow = list.getByRole('row').filter({ hasText: 'Coding' })
  await expect(narrow.getByRole('cell').nth(0)).toContainText('Client model')
  await expect(narrow.getByRole('cell').nth(1)).toContainText('Upstream model')
  await expect(narrow.getByRole('cell').nth(2)).toContainText('Priority')
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})
