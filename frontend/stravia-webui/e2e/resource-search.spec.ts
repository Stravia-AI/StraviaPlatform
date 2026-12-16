import { expect, test, type Page } from '@playwright/test'
import { prepareApp } from './prepare-app'

const providers = ['OpenAI', 'Anthropic · Claude Code Pro', 'DeepSeek', 'Google Gemini', 'Local Ollama'].map(
  (name, index) => ({
    id: ['openai', 'anthropic', 'deepseek', 'google', 'local'][index],
    name,
    vendor: ['openai', 'anthropic', 'openai-compatible', 'openai-compatible', 'openai-compatible'][index],
    channel: 'default',
    protocol: index === 1 ? 'anthropic-messages' : 'openai-compatible',
    base_url: 'https://example.invalid/v1',
    is_enabled: true,
    model_inventory: {
      available: index === 1 ? 2 : 1,
      total: index === 1 ? 2 : 1,
      in_progress: false,
      last_check: null,
      route_purposes: ['inference'],
    },
    cost_plan: index === 4 ? { basis: 'none' } : { basis: 'usage' },
    created_at: '',
    updated_at: '',
  }),
)
const models = [
  'Claude Opus 4.6',
  'Claude Sonnet 4.5',
  'DeepSeek V3.2',
  'GPT-5.4',
  'Gemini 3 Pro',
  'Llama 3.3 70B',
].map((display_name, index) => {
  const model_id = display_name.toLowerCase().replaceAll(' ', '-')
  const provider_id = providers[[1, 1, 2, 0, 3, 4][index]].id
  const target = (model: string, priority: number, purpose_mismatch: boolean) => ({
    id: model,
    model_id,
    model,
    backend_kind: 'provider',
    provider_id,
    priority,
    enabled: true,
    purpose_mismatch,
    route_purposes: purpose_mismatch ? [] : ['inference'],
    first_token_timeout_ms: 60000,
    target_retry_budget: 5,
    target_cooldown_ms: 120000,
    thinking_level_map: [],
  })
  return {
    id: model_id,
    model_id,
    display_name,
    is_enabled: true,
    purpose: 'inference',
    web_search_bound: false,
    balance: 'traffic_equalization',
    supported_thinking_levels: [],
    supports_image_input: index !== 2 && index !== 5,
    context_window: [200000, 200000, 128000, 128000, 1000000, 128000][index],
    targets: [
      target(model_id, 1, index === 5),
      ...([1, 2].includes(index) ? [target(model_id + '-legacy', index === 2 ? 2 : 1, true)] : []),
    ],
  }
})

test.use({ locale: 'zh-CN', timezoneId: 'Asia/Shanghai', colorScheme: 'dark', deviceScaleFactor: 1 })

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.clock.setFixedTime(new Date('2026-12-15T00:03:00+08:00'))
  await page.addInitScript(() => {
    localStorage.setItem('stravia-locale', 'zh-CN')
    if (location.pathname === '/admin/models') localStorage.setItem('stravia-experimental-features', 'true')
    localStorage.setItem('stravia-sidebar-state', innerWidth < 768 ? 'collapsed' : 'expanded')
  })
  await page.route('**/api/v1/**/logo', (route) => route.fulfill({ status: 404 }))
  await page.route('**/api/v1/stats/providers**', (route) => {
    const params = new URL(route.request().url()).searchParams
    const day = Number(params.get('end_at')) - Number(params.get('start_at')) === 86400000
    return route.fulfill({
      json: {
        data: providers.map((p, i) => ({
          provider_id: p.id,
          provider: p.name,
          upstream_request_count: [671, 559, 353, 246, 134][i],
          upstream_error_count: day ? [0, 4, 50, 0, 0][i] : 0,
          currency: { kind: 'usd', symbol: '$' },
          allocated_cost: {
            amount: ['180.29', '20.00', '5.29', '50.02', '0'][i],
            known_count: 1,
            unknown_count: i === 3 ? 1 : 0,
          },
        })),
      },
    })
  })
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: providers } }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: models } }))
  await page.route('**/api/v1/stats/models**', (route) => {
    const params = new URL(route.request().url()).searchParams
    const day = Number(params.get('end_at')) - Number(params.get('start_at')) === 86400000
    return route.fulfill({
      json: {
        data: models.map((model, index) => ({
          model_id: model.id,
          deleted: false,
          request_count: day ? [254, 423, 146, 831, 235, 81][index] : 1000,
          currency: { kind: 'usd', symbol: '$' },
          cost: { amount: '104.93', known_count: 1, unknown_count: 0 },
        })),
      },
    })
  })
  await page.route('**/api/v1/models/claude-sonnet-4.5/target-statuses', (route) =>
    route.fulfill({ json: { data: models[1].targets.map((t) => ({ ...t, target_id: t.id, state: 'available' })) } }),
  )
  await page.route('**/api/v1/models/claude-sonnet-4.5', (route) => route.fulfill({ json: { data: models[1] } }))
  await page.route('**/api/v1/providers/anthropic/models', (route) =>
    route.fulfill({
      json: {
        data: {
          models: models[1].targets.map((target) => ({
            id: target.model,
            name: target.purpose_mismatch ? null : models[1].display_name,
            available: true,
            route_purposes: target.route_purposes,
            specification: target.purpose_mismatch
              ? {}
              : { limit: { context: 200000 }, modalities: { input: ['text', 'image'], output: ['text'] } },
          })),
        },
      },
    }),
  )
})

async function capture(page: Page, name: string) {
  if (name === 'desktop-providers' || name === 'desktop-models') {
    const input = page.getByRole('group', { name: /搜索模型|搜索供应商/ })
    const quick = page.getByRole('button', { name: /支持图片 4|有上游错误 2/ })
    expect((await input.boundingBox())?.height).toBeCloseTo(32, 0)
    expect((await quick.boundingBox())?.height).toBeCloseTo(26, 0)
  }
  if (!process.env.RESOURCE_SCREENSHOTS) return
  await page.evaluate(() => document.fonts.ready)
  await page.screenshot({ path: process.env.RESOURCE_SCREENSHOTS + '/' + name + '.png', animations: 'disabled' })
}

test('resource filters count other groups and retain a removable zero match', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin/models')
  const input = page.getByRole('textbox', { name: /搜索模型/ })
  await expect(input).toBeVisible()
  await expect(page.getByRole('button', { name: '支持图片 4' })).toBeVisible()
  await expect(page.getByRole('row', { name: /Claude Sonnet/ })).toContainText('近 24 小时 423 次请求')
  await capture(page, 'desktop-models')
  await page.keyboard.press('/')
  await expect(input).toBeFocused()
  await input.fill('Anthropic legacy')
  const filter = page.getByRole('button', { name: '筛选', exact: true })
  await filter.click()
  const panel = page.getByRole('dialog', { name: '筛选' })
  await panel.getByRole('button', { name: '部分可用 1' }).click()
  await expect(panel.getByRole('button', { name: '查看 1 项' })).toBeVisible()
  await capture(page, 'state-models-filter')
  await page.keyboard.press('Escape')
  await expect(filter).toBeFocused()
  await expect(panel).toBeHidden()
  await input.fill('ＤＥＥＰＳＥＥＫ  128Ｋ')
  await expect(page.getByRole('button', { name: '部分可用 0' })).toBeEnabled()
  await page.getByRole('button', { name: '部分可用 0' }).click()
  await expect(page.getByText('DeepSeek V3.2', { exact: true }).filter({ visible: true })).toBeVisible()
  await input.press('Escape')
  await expect(input).toHaveValue('')
  await input.press('Escape')
  await expect(input).not.toBeFocused()
  await filter.click()
  const service = panel.getByRole('combobox', { name: '全部供应商' })
  await service.fill('anthropic')
  await page.getByRole('option', { name: /Anthropic.* 2.*anthropic/ }).click()
  await service.fill('deepseek')
  await page.getByRole('option', { name: /DeepSeek 1/ }).click()
  await expect(panel.getByRole('button', { name: '查看 3 项' })).toBeVisible()
  await panel.getByRole('button', { name: '支持图片 2' }).click()
  await expect(panel.getByRole('button', { name: 'DeepSeek 0' })).toBeEnabled()
  await panel.getByRole('button', { name: '查看 2 项' }).click()
  await expect(panel).toBeHidden()
  await expect(page.getByRole('button', { name: '支持图片 2' })).toHaveAttribute('aria-pressed', 'true')
  await input.fill('Claude')
  await filter.click()
  await panel.getByRole('button', { name: '重置筛选' }).click()
  await page.keyboard.press('Escape')
  await expect(panel).toBeHidden()
  await expect(input).toHaveValue('Claude')
  await expect(page.getByRole('button', { name: '支持图片 2' })).toHaveAttribute('aria-pressed', 'false')
})
test('model marks follow calling IDs, not display names or relay providers, at both widths', async ({ page }) => {
  const data = ['gpt-6.3-astra', 'openrouter/Claude-Sonnet-4.5', 'fast', 'gemini-3-pro'].map((model_id, index) => ({
    ...models[0],
    id: String(index),
    model_id,
    display_name: ['Writing', 'Long context', 'GPT-5.4', 'Analysis'][index],
  }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data } }))
  await page.route(/\/google[.-][^/]*\.svg/, (route) => route.abort())
  await page.goto('/admin/models')
  for (const width of [1440, 320]) {
    await page.setViewportSize({ width, height: 900 })
    const rows = page.locator(width === 320 ? '.model-list .route-mobile-row' : '.route-desktop-table tbody tr')
    const row = (name: string) => rows.filter({ has: page.getByRole('link', { name, exact: true }) })
    for (const [name, lab] of [
      ['Writing', 'openai'],
      ['Long context', 'anthropic'],
    ]) {
      const image = row(name).locator('img')
      await expect(image).toHaveAttribute('src', new RegExp(`/${lab}[.-]`))
      await expect.poll(() => image.evaluate((img: HTMLImageElement) => img.naturalWidth)).toBeGreaterThan(0)
    }
    for (const name of ['GPT-5.4', 'Analysis']) {
      await expect(row(name).locator('.lucide-boxes')).toBeVisible()
      await expect(row(name).locator('img')).toHaveCount(0)
    }
  }
})

test('model status and client ID lead to independent actions even in a short workspace', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  const runtime: string[] = []
  page.on('request', (request) => {
    if (request.url().endsWith('/target-statuses')) runtime.push(request.url())
  })
  await page.setViewportSize({ width: 1090, height: 760 })
  await page.goto('/admin/models')
  const llama = page.getByRole('row', { name: /Llama 3.3/ })
  await expect(llama).toContainText('目标不可用')
  await expect(llama).toContainText('已启用')
  await expect(llama).toContainText('近 24 小时 81 次请求')
  await expect(llama).toBeInViewport({ ratio: 1 })
  await expect(page.getByRole('row', { name: /DeepSeek/ })).toContainText('后备可用 1/2')
  await expect(page.getByRole('table')).not.toContainText(/Anthropic|legacy|Local Ollama/)
  await capture(page, 'state-models-short')
  await page.setViewportSize({ width: 1440, height: 900 })
  const input = page.getByRole('textbox', { name: /搜索模型/ })
  await input.fill('Anthropic legacy')
  await page.getByRole('button', { name: '筛选', exact: true }).click()
  const panel = page.getByRole('dialog', { name: '筛选' })
  await panel.getByRole('button', { name: '部分可用 1' }).click()
  await panel.getByRole('button', { name: '查看 1 项' }).click()
  await expect(page.getByText('1 / 6 项')).toBeVisible()
  const sonnet = page.getByRole('row', { name: /Claude Sonnet/ })
  await sonnet.getByRole('button', { name: '复制完整值' }).click()
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe('claude-sonnet-4.5')
  await expect(page).toHaveURL(/\/admin\/models$/)
  expect(runtime).toEqual([])
  await sonnet.getByRole('link', { name: /部分可用 1\/2/ }).click()
  await expect(page).toHaveURL(/\/models\/claude-sonnet-4\.5$/)
  await expect(page.getByRole('button', { name: '编辑请求目标 1', exact: true })).toContainText('claude-sonnet-4.5')
  await expect(page.getByRole('button', { name: '编辑请求目标 2', exact: true })).toContainText(
    'claude-sonnet-4.5-legacy',
  )
  await expect(page.getByText('已复制到剪贴板')).toBeHidden()
  await capture(page, 'state-models-detail')
  await page.goBack()
  await expect(input).toHaveValue('Anthropic legacy')
  await page.getByRole('button', { name: '清除', exact: true }).click()
  await page.getByRole('button', { name: '目标不可用 1' }).click()
  await expect(llama).toBeVisible()
  await expect(sonnet).toBeHidden()
  await page.getByRole('button', { name: '目标不可用 1' }).click()
  await page.getByRole('button', { name: '排序', exact: true }).click()
  await page.getByRole('menuitem', { name: '按目标状态与能力降序排列' }).click()
  const rows = page.getByRole('row')
  await expect(rows.nth(1)).toContainText('Llama')
  await expect(rows.nth(2)).toContainText('DeepSeek')
  await expect(rows.nth(3)).toContainText('Sonnet')
  for (const width of [920, 768, 500]) {
    await page.setViewportSize({ width, height: 760 })
    await expect(input).toBeInViewport()
    await expect(page.getByRole('button', { name: /Llama.*更多操作/ })).toBeInViewport({ ratio: 1 })
  }
})

test('models exclude draining and reconnecting nodes from new work', async ({ page }) => {
  const workers = [
    { id: 'drain', name: 'Drain', admin_state: 'draining', connection_state: 'online' },
    { id: 'grace', name: 'Grace', admin_state: 'active', connection_state: 'reconnecting_grace' },
  ]
  await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: workers } }))
  const data = workers.map(({ id }, index) => ({
    ...models[index],
    targets: [
      { backend_kind: 'worker', worker_id: id, model: 'private', engine_id: 'engine', enabled: true, priority: 1 },
    ],
  }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: [...data, models[2]] } }))
  await page.goto('/admin/models')
  await expect(page.getByRole('button', { name: '目标不可用 2' })).toBeVisible()
  await page.getByRole('button', { name: '筛选', exact: true }).click()
  await page.getByRole('combobox', { name: '全部供应商' }).fill('deepseek')
  await page.getByRole('option', { name: /DeepSeek 1/ }).click()
  await page.getByRole('button', { name: '查看 1 项' }).click()
  await expect(page.getByRole('row', { name: /DeepSeek/ })).toBeVisible()
  await expect(page.getByRole('row', { name: /Opus/ })).toHaveCount(0)
})

test('mixed backends count only enabled targets and never turn missing stats into zero', async ({ page }) => {
  const provider = models[0].targets[0]
  const disabled = { ...provider, enabled: false, priority: 5, model: 'shadow', provider_id: 'missing' }
  const worker = {
    backend_kind: 'worker',
    worker_id: 'node',
    engine_id: 'engine-x',
    model: 'private-engine-model',
    enabled: true,
    priority: 3,
  }
  await page.route('**/api/v1/workers', (route) =>
    route.fulfill({
      json: { data: [{ id: 'node', name: 'Hidden node', admin_state: 'active', connection_state: 'offline' }] },
    }),
  )
  await page.route('**/api/v1/models', (route) =>
    route.fulfill({
      json: {
        data: [
          { ...models[0], targets: [disabled, worker, provider] },
          { ...models[1], targets: [disabled] },
          { ...models[2], targets: [{ ...worker, worker_id: 'absent' }] },
        ],
      },
    }),
  )
  await page.route('**/api/v1/stats/models**', (route) =>
    route.fulfill({
      json: {
        data: [
          { model_id: models[1].id, request_count: 0, deleted: false },
          { model_id: models[0].id, request_count: 18, deleted: true },
        ],
      },
    }),
  )
  await page.goto('/admin/models')
  const first = page.getByRole('row', { name: /Opus/ })
  await expect(first).toContainText('后备可用 1/2')
  await expect(first).not.toContainText(/engine-x|Hidden node|private-engine-model|shadow|近 24 小时/)
  const second = page.getByRole('row', { name: /Sonnet/ })
  await expect(second).toContainText('近 24 小时 0 次请求')
  await expect(second).toContainText('无启用目标')
  await expect(page.getByRole('row', { name: /DeepSeek/ })).toContainText('目标状态未知')
  await page.getByRole('textbox', { name: /搜索模型/ }).fill('engine-x hidden node shadow')
  await expect(first).toBeVisible()
  await expect(second).toBeHidden()
})

test('failed provider query preserves models and separates unknown, failed and unavailable targets', async ({
  page,
}) => {
  const gate = Promise.withResolvers<void>()
  let failed = true
  await page.route('**/api/v1/providers', async (route) => {
    await gate.promise
    if (failed) return route.fulfill({ status: 500, json: { error: 'Test provider list unavailable' } })
    await route.fallback()
  })
  await page.goto('/admin/models')
  const llama = page.getByRole('row', { name: /Llama/ })
  await expect(llama).toContainText('目标状态未知')
  gate.resolve()
  await expect(llama).toContainText('目标状态读取失败')
  await expect(page.getByRole('button', { name: '目标不可用 0' })).toBeVisible()
  failed = false
  await page.getByRole('button', { name: '重试', exact: true }).click()
  await expect(llama).toContainText('目标不可用')
  await expect(page.getByRole('button', { name: '目标不可用 1' })).toBeVisible()
})

test.describe('touch filters', () => {
  test.use({ hasTouch: true, viewport: { width: 390, height: 844 } })
  test('provider status stays with the name without displacing actions or hiding warnings', async ({ page }) => {
    const longName = 'very-long-provider-name-'.repeat(4)
    await page.route('**/api/v1/providers', (route) =>
      route.fulfill({
        json: {
          data: [providers[0], { ...providers[1], name: longName, is_enabled: false, credential_status: 'invalid' }],
        },
      }),
    )
    await page.goto('/admin/providers')
    const main = page.getByRole('main')
    const name = main.getByRole('link', { name: 'OpenAI', exact: true })
    const enabled = main.getByText('已启用', { exact: true }).filter({ visible: true })
    const disabled = main.getByText('已禁用', { exact: true }).filter({ visible: true })
    const warning = main.getByText('凭据失效', { exact: true }).filter({ visible: true })
    await expect(warning).toBeVisible()
    await page.evaluate(() => document.fonts.ready)
    for (const width of [390, 320]) {
      await page.setViewportSize({ width, height: 844 })
      const title = (await name.boundingBox())!
      const status = (await enabled.boundingBox())!
      expect(status.x).toBeGreaterThan(title.x + title.width)
      expect(Math.abs(status.y + status.height / 2 - title.y - title.height / 2)).toBeLessThan(2)
      const long = (await main.getByRole('link', { name: longName }).boundingBox())!
      const more = main.getByRole('button', { name: new RegExp(longName) })
      await expect(more).toBeInViewport({ ratio: 1 })
      expect((await more.boundingBox())!.x).toBeGreaterThan(long.x + long.width)
      expect((await disabled.boundingBox())!.y).toBeGreaterThanOrEqual(long.y + long.height)
      await expect(warning).toBeInViewport()
      expect(await main.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
    }
  })
  test('preserves model filters across details, IME composition and resizing', async ({ page }) => {
    await page.goto('/admin/models')
    const input = page.getByRole('textbox', { name: /搜索模型/ })
    const llama = page.getByRole('link', { name: 'Llama 3.3 70B' })
    await expect(llama).toBeVisible()
    await expect(page.getByRole('link', { name: /部分可用 1\/2/ })).toBeVisible()
    await capture(page, 'mobile-models')
    await page.setViewportSize({ width: 320, height: 780 })
    await expect(page.getByRole('link', { name: /部分可用 1\/2/ })).toBeInViewport()
    await capture(page, 'state-models-narrow')
    await input.focus()
    await input.dispatchEvent('compositionstart')
    await page.keyboard.insertText('Claude')
    await expect(llama).toBeVisible()
    await input.dispatchEvent('compositionend', { data: 'Claude' })
    await expect(llama).toBeHidden()
    await input.press('/')
    await expect(input).toHaveValue('Claude/')
    await input.fill('Claude')
    await page.getByRole('button', { name: '支持图片 2' }).click()
    await page.getByRole('link', { name: 'Claude Sonnet 4.5' }).click()
    await expect(page).toHaveURL(/models\/claude-sonnet-4.5/)
    await page.goBack()
    await expect(input).toHaveValue('Claude')
    await expect(page.getByRole('button', { name: '支持图片 2' })).toHaveAttribute('aria-pressed', 'true')
    await page.setViewportSize({ width: 1440, height: 900 })
    await expect(input).toHaveValue('Claude')
    await expect(llama).toBeHidden()
    await expect(page.getByRole('button', { name: '支持图片 2' })).toHaveAttribute('aria-pressed', 'true')
  })
  test('duplicate model names keep their client ID, status and link on the same mobile item', async ({
    page,
    context,
  }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write'])
    await page.route('**/api/v1/models', (route) =>
      route.fulfill({ json: { data: models.slice(0, 2).map((model) => ({ ...model, display_name: 'Duplicate' })) } }),
    )
    await page.goto('/admin/models')
    await expect(page.getByRole('link', { name: 'Duplicate' })).toHaveCount(2)
    const copy = page.getByRole('button', { name: '复制完整值' })
    await copy.nth(1).click()
    await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe('claude-sonnet-4.5')
    await page.getByRole('link', { name: /部分可用 1\/2/ }).click()
    await expect(page).toHaveURL(/\/models\/claude-sonnet-4\.5$/)
  })
  test('provider sheet synchronizes quick filters and recovers from no match', async ({ page }) => {
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: allowanceTargets() } }))
    await page.goto('/admin/providers')
    const input = page.getByRole('textbox', { name: /搜索供应商/ })
    const filter = page.getByRole('button', { name: '筛选', exact: true })
    await expect(page.getByRole('button', { name: '有上游错误 2' })).toBeVisible()
    await expect(page.getByRole('button', { name: '额度预警 2' })).toBeVisible()
    await filter.click()
    const panel = page.getByRole('dialog', { name: '筛选' })
    await panel.getByRole('button', { name: '有上游错误 2' }).click()
    await expect(panel.getByRole('button', { name: '查看 2 项' })).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(filter).toBeFocused()
    await input.fill('ｃｌａｕｄｅ  MESSAGES')
    await expect(page.getByText('1 / 5 项')).toBeVisible()
    await page.getByRole('button', { name: '清除搜索', exact: true }).click()
    await expect(page.getByText('2 / 5 项')).toBeVisible()
    await page.getByRole('button', { name: '清除', exact: true }).click()
    await input.fill('no-match-42')
    await input.blur()
    const clear = page.getByRole('button', { name: '清除搜索和筛选' })
    await expect(clear).toBeVisible()
    await expect(page.getByRole('link', { name: '额度总览' })).toBeVisible()
    const quick = page.getByRole('button', { name: '额度预警 0' })
    await expect(quick).toBeDisabled()
    await page.evaluate(() => document.fonts.ready)
    const add = (await page.getByRole('button', { name: '添加供应商' }).boundingBox())!
    const search = (await page.getByRole('group', { name: /搜索供应商/ }).boundingBox())!
    const changes = (await page.getByRole('button', { name: '变更记录' }).boundingBox())!
    const condition = (await quick.boundingBox())!
    const count = (await page.getByText('0 / 5 项').boundingBox())!
    expect(add.height).toBe(32)
    expect(search.y - add.y - add.height).toBeCloseTo(24, 0)
    expect(search.height).toBe(36)
    expect(changes.y + changes.height / 2).toBeCloseTo(search.y + search.height / 2, 0)
    expect(condition.height).toBe(32)
    expect(condition.y - search.y - search.height).toBeCloseTo(10, 0)
    expect(count.y + count.height / 2).toBeCloseTo(condition.y + condition.height / 2, 0)
    await capture(page, 'state-search-empty')
    await clear.click()
    await expect(page.getByText('共 5 项')).toBeVisible()
    await expect(input).toHaveValue('')
    await expect(page.getByText('Local Ollama', { exact: true }).filter({ visible: true })).toBeVisible()
    await filter.tap()
    await panel.getByRole('button', { name: '排序', exact: true }).tap()
    await page.getByRole('menuitem', { name: '按供应商升序排列' }).tap()
    await panel.getByRole('button', { name: '查看 5 项' }).tap()
    await expect(page.getByRole('button', { name: /更多操作/ }).first()).toHaveAccessibleName(/Anthropic/)
  })
})

test('provider filters use 24-hour errors and confirmed inventory counts', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin/providers')
  const multiple = page.getByRole('button', { name: '多个可用模型 1' })
  await expect(multiple).toBeVisible()
  await expect(page.getByRole('button', { name: '有上游错误 2' })).toBeVisible()
  await multiple.click()
  await expect(page.getByRole('button', { name: '有上游错误 1' })).toBeVisible()
  await expect(page.getByText('Anthropic · Claude Code Pro', { exact: true }).filter({ visible: true })).toBeVisible()
  await expect(page.getByText('DeepSeek', { exact: true })).toHaveCount(0)
})
test('returning from a provider restores its sorted position and does not persist the query', async ({ page }) => {
  const many = Array.from({ length: 35 }, (_, i) => ({
    ...providers[1],
    id: 'example-' + i,
    name: 'Example ' + String(i).padStart(2, '0'),
  }))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: many } }))
  await page.setViewportSize({ width: 1440, height: 700 })
  await page.goto('/admin/providers')
  const input = page.getByRole('textbox', { name: /搜索供应商/ })
  await input.fill('ＥＸＡＭＰＬＥ messages')
  await page.getByRole('button', { name: '多个可用模型 35' }).click()
  await page.getByRole('button', { name: '排序', exact: true }).click()
  await page.getByRole('menuitem', { name: '按供应商升序排列' }).click()
  await page.getByRole('button', { name: '按供应商降序排列' }).click()
  const link = page.getByRole('link', { name: 'Example 01', exact: true })
  await expect(link).not.toBeInViewport()
  await link.click()
  await expect(page).toHaveURL(/providers\/example-1\?/)
  await page.goBack()
  await expect(input).toHaveValue('ＥＸＡＭＰＬＥ messages')
  await expect(page.getByRole('button', { name: '多个可用模型 35' })).toHaveAttribute('aria-pressed', 'true')
  await expect(link).toBeInViewport()
  await page.reload()
  await expect(input).toHaveValue('')
  await expect(page.getByRole('link', { name: 'Example 34', exact: true })).toBeInViewport()
})
test('late provider activity honors the current query and does not index credentials', async ({ page }) => {
  const delayed = Promise.withResolvers<void>()
  await page.route('**/api/v1/stats/providers**', async (route) => {
    await delayed.promise
    await route.fallback()
  })
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: {
        data: providers.map((provider) => ({
          ...provider,
          base_url: 'https://demo:excluded-userinfo@example.invalid/v1?token=excluded-query',
        })),
      },
    }),
  )
  await page.goto('/admin/providers')
  const input = page.getByRole('textbox', { name: /搜索供应商/ })
  await input.fill('Claude')
  await input.fill('deepseek')
  delayed.resolve()
  await page.getByRole('button', { name: '有上游错误 1' }).click()
  await expect(input).toHaveValue('deepseek')
  await expect(page.getByText('1 / 5 项')).toBeVisible()
  for (const term of ['excluded-userinfo', 'excluded-query']) {
    await input.fill(term)
    await expect(page.getByText('0 / 5 项')).toBeVisible()
  }
  await input.fill('example.invalid')
  await expect(page.getByText('2 / 5 项')).toBeVisible()
})

function allowanceTargets() {
  const fetched_at = '2026-12-15T00:00:00+08:00'
  const balance = (value: number, currency: string) => ({
    key: 'credits_balance',
    label: 'Balance',
    kind: 'balance',
    remaining: { value, unit: 'currency', currency },
    condition: 'normal',
    guarded: false,
    forecast: { status: 'unknown' },
  })
  const weekly = {
    key: 'weekly',
    label: 'Weekly',
    kind: 'quota_window',
    used_percent: 69,
    reset_at: Date.parse('2026-12-17T00:00:00+08:00'),
    condition: 'normal',
    guarded: false,
    forecast: { status: 'no_risk', projected_remaining_percent: 14.5 },
  }
  const short = {
    ...weekly,
    key: '5h',
    guarded: true,
    condition: 'tight',
    used_percent: 88,
    reset_at: Date.parse('2026-12-15T02:00:00+08:00'),
    forecast: { status: 'will_exhaust', exhausts_at: Date.parse('2026-12-15T00:45:00+08:00') },
  }
  const daily = {
    key: 'requests',
    label: '每日请求',
    kind: 'request_allowance',
    guarded: false,
    used: { value: 100, unit: 'requests' },
    remaining: { value: 0, unit: 'requests' },
    limit: { value: 100, unit: 'requests' },
    condition: 'exhausted',
    reset_at: Date.parse('2026-12-15T04:00:00+08:00'),
    forecast: { status: 'unknown' },
  }
  return providers.slice(0, 4).map((provider, i) => {
    const target = {
      provider_id: provider.id,
      provider_name: provider.name,
      catalog_provider_id: provider.vendor,
      channel: 'default',
      suspension: null,
      guard_supported: i === 1,
    }
    return {
      ...target,
      refreshing: false,
      snapshot: {
        ...target,
        status: 'fresh',
        missing_guarded_keys: [],
        fetched_at,
        models: [],
        ...[
          {
            status: 'stale',
            fetched_at: '2026-12-14T23:00:00+08:00',
            allowances: [balance(24.5, 'USD')],
            error: { category: 'rate_limited', message: 'Rate limited' },
          },
          { plan_label: 'Pro', allowances: [weekly, short] },
          { allowances: [balance(9.99, 'CNY')] },
          { allowances: [], models: [{ model: 'gemini-3-pro', allowances: [daily] }] },
        ][i],
      },
    }
  })
}

test.describe('provider allowance navigation', () => {
  test.use({ viewport: { width: 1440, height: 900 } })
  test.beforeEach(async ({ page }) => {
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: allowanceTargets() } }))
    await page.route('**/api/v1/providers/local/cost-plans', (route) =>
      route.fulfill({
        json: {
          data: [
            {
              id: 'none',
              provider_id: 'local',
              basis: 'none',
              effective_from: Date.parse('2026-08-17T08:00:00+08:00'),
            },
          ],
        },
      }),
    )
  })
  test('keeps providers usable during eligibility lookup and retries once for the whole list', async ({ page }) => {
    const pending = Promise.withResolvers<void>()
    let fail = true
    await page.route('**/api/v1/provider-allowances', async (route) => {
      await pending.promise
      if (fail) return route.fulfill({ status: 503, json: { error: 'offline' } })
      return route.fulfill({ json: { data: [] } })
    })
    await page.goto('/admin/providers')
    const main = page.getByRole('main')
    await expect(main.getByText('共 5 项')).toBeVisible()
    await expect(main).not.toContainText('无法加载供应商额度')
    pending.resolve()
    const retry = main.getByRole('button', { name: '重试' })
    await expect(retry).toHaveCount(1)
    fail = false
    await retry.click()
    await expect(retry).toBeHidden()
    await expect(main).not.toContainText('额度')
    await page.goto('/admin/providers/allowances')
    await expect(main.getByRole('heading', { name: '暂无额度数据' })).toBeVisible()
    await expect(main).not.toContainText('全部刷新')
    await expect(main).not.toContainText('更新于')
    await expect(main.getByRole('link', { name: '管理供应商' })).toHaveAttribute('href', '/admin/providers')
  })
  test('a pending first read can only be refreshed once, and a changed target set releases the tab', async ({
    page,
  }) => {
    const pending = Promise.withResolvers<void>()
    const [original] = allowanceTargets()
    let eligible = true
    let refreshes = 0
    await page.route('**/api/v1/provider-allowances', (route) =>
      route.fulfill({ json: { data: eligible ? [{ ...original, snapshot: undefined }] : [] } }),
    )
    await page.route('**/api/v1/provider-allowances/openai/refresh', async (route) => {
      refreshes++
      await pending.promise
      await route.fulfill({ json: { data: original.snapshot } })
    })
    await page.goto('/admin/providers/openai?view=allowance')
    await expect(page.getByText('尚未查询')).toBeVisible()
    const button = page.getByRole('button', { name: '刷新', exact: true })
    await button.click()
    await expect(button).toBeDisabled()
    await expect(page.getByText('查询中')).toBeVisible()
    eligible = false
    pending.resolve()
    await expect(page.getByRole('link', { name: '连接设置' })).toHaveAttribute('aria-current', 'page')
    await expect(page.getByRole('link', { name: '额度' })).toHaveCount(0)
    expect(refreshes).toBe(1)
  })
  test('disambiguates same-named connections and distinguishes failed, unchecked and zero without reset', async ({
    page,
  }) => {
    const targets = allowanceTargets()
    const [stale, , balance] = targets
    const data = [
      { ...stale, snapshot: { ...stale.snapshot, status: 'error', allowances: [], fetched_at: undefined } },
      { ...targets[1], snapshot: undefined },
      {
        ...balance,
        snapshot: {
          ...balance.snapshot,
          allowances: [
            {
              key: 'credits',
              kind: 'balance',
              condition: 'exhausted',
              forecast: { status: 'unknown' },
              remaining: { value: 0, unit: 'currency', currency: 'CNY' },
            },
          ],
        },
      },
    ]
    await page.route('**/api/v1/provider-allowances', (route) =>
      route.fulfill({ json: { data: data.map((t) => ({ ...t, provider_name: 'Same' })) } }),
    )
    await page.goto('/admin/providers/allowances')
    const rows = page.getByRole('list', { name: '额度矩阵' }).locator(':scope > li')
    await expect(rows.filter({ hasText: '尚未检测' }).getByRole('link', { name: '额度', exact: true })).toHaveAttribute(
      'href',
      '/admin/providers/anthropic?view=allowance',
    )
    await expect(rows.filter({ hasText: '不可用' })).toContainText('频率受限')
    const zero = rows.filter({ hasText: '0.00 CNY' })
    await expect(zero).not.toContainText('耗尽')
    await expect(zero.getByRole('progressbar')).toHaveCount(0)
    await expect(zero).not.toContainText('重置')
    await zero.getByRole('link', { name: '额度', exact: true }).click()
    await expect(page).toHaveURL(/deepseek[?]view=allowance/)
  })
  test('overview status and keywords share one result count and clear action', async ({ page }) => {
    await page.goto('/admin/providers/allowances')
    await page.getByRole('button', { name: '额度预警 2' }).click()
    await page.getByRole('textbox', { name: '搜索供应商' }).fill('DeepSeek')
    await expect(page.getByText('0 / 4 项')).toBeVisible()
    await page.getByRole('button', { name: '清除搜索和筛选' }).click()
    await expect(page.getByRole('list', { name: '额度矩阵' }).locator(':scope > li')).toHaveCount(4)
  })

  test('provider list filters unknown allowance independently of unchecked', async ({ page }) => {
    const data = allowanceTargets()
    data[2].snapshot.allowances = []
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data } }))
    await page.goto('/admin/providers')
    await page.getByRole('button', { name: '筛选', exact: true }).click()
    await page.getByRole('button', { name: '未计算 1' }).click()
    await expect(page.getByText('1 / 5 项')).toBeVisible()
  })

  test('detail refresh reports a stale upstream response instead of success', async ({ page }) => {
    const [original] = allowanceTargets()
    await page.route('**/api/v1/provider-allowances/openai/refresh', (route) =>
      route.fulfill({ json: { data: original.snapshot } }),
    )
    await page.goto('/admin/providers/openai?view=allowance')
    await page.getByRole('button', { name: '刷新', exact: true }).click()
    await expect(page.getByText('本次刷新失败，当前显示上次成功结果。', { exact: true })).toBeVisible()
    await expect(page.getByText(/已刷新 OpenAI/)).toHaveCount(0)
  })

  test('compares targets and manages account windows without switching views', async ({ page }) => {
    const actions: string[] = []
    page.on('request', (request) => {
      if (request.url().includes('/provider-allowances/')) actions.push(request.method())
    })
    await page.route('**/api/v1/provider-allowances/*/refresh', (route) =>
      route.fulfill({
        json: {
          data: allowanceTargets().find((target) =>
            route
              .request()
              .url()
              .endsWith('/' + target.provider_id + '/refresh'),
          )?.snapshot,
        },
      }),
    )
    await page.goto('/admin/providers')
    await page.getByRole('link', { name: '额度总览' }).click()
    const rows = page.getByRole('list', { name: '额度矩阵' }).locator(':scope > li')
    await expect(rows).toHaveCount(4)
    await expect(rows.first()).toContainText('Google Gemini')
    await expect(rows.first()).toContainText('模型已耗尽')
    await expect(page.getByRole('button', { name: '额度预警 2' })).toBeVisible()
    await expect(page.getByRole('link', { name: '额度矩阵' })).toHaveCount(0)
    const quotas = rows.nth(1).getByRole('table', { name: '额度矩阵' })
    await expect(quotas.getByRole('columnheader')).toHaveText(['剩余', '5 小时', '每周'])
    await expect(quotas.getByRole('cell')).toContainText(['12%', '31%'])
    await expect(page.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', '已耗尽 0')
    await capture(page, 'desktop-quota')
    await page.getByRole('combobox', { name: '预警优先' }).click()
    await page.getByRole('option', { name: '最早重置' }).click()
    await expect(rows.first()).toContainText('Anthropic')
    const input = page.getByRole('textbox', { name: '搜索供应商' })
    await input.fill('ＧＥＭＩＮＩ pro')
    await expect(rows).toHaveCount(1)
    await input.press('Escape')
    await expect(rows).toHaveCount(4)
    await page.getByRole('combobox', { name: '最早重置' }).click()
    await page.getByRole('option', { name: '名称' }).click()
    await expect(rows.last()).toContainText('OpenAI')
    await page.getByRole('button', { name: '额度预警 2' }).click()
    await expect(rows).toHaveCount(2)
    await page.getByRole('button', { name: '全部 4' }).click()
    await rows
      .first()
      .getByRole('button', { name: /额度详情/ })
      .click()
    await expect(rows.first().getByRole('switch')).toHaveCount(2)
    await expect(page.getByRole('region', { name: '重置时间轴' })).toBeVisible()
    await capture(page, 'state-quota-matrix')
    expect(actions).toEqual([])
    await page.getByRole('button', { name: '全部刷新' }).click()
    await expect.poll(() => actions).toEqual(['POST', 'POST', 'POST', 'POST'])
    await expect(rows.last()).toContainText('本次刷新失败，当前显示上次成功结果。')
    await expect(page.getByText('已刷新全部供应商额度。')).toHaveCount(0)
    await rows.first().getByRole('link', { name: '额度', exact: true }).click()
    // 总览侧栏也有“账户额度”标题，先确认详情导航已经完成再返回。
    await expect(page).toHaveURL('/admin/providers/anthropic?view=allowance')
    await expect(page.getByRole('heading', { name: '账户额度' })).toBeVisible()
    await page.goBack()
    await expect(rows.first().getByRole('switch')).toHaveCount(2)
    await expect(page.getByRole('combobox', { name: '名称' })).toBeVisible()
    await expect(rows.first()).toContainText('Anthropic')
  })
  test('locating a weekly window focuses its matrix cell without opening details', async ({ page }) => {
    await page.goto('/admin/providers/allowances')
    const weekly = page.getByRole('button', { name: /定位 .*每周窗口/ })
    await expect(weekly).toBeVisible()
    await weekly.click()
    await expect(page.getByRole('cell', { name: '31%' }).locator(':focus')).toBeFocused()
    await expect(page.getByRole('button', { name: /Anthropic.*额度详情/ })).toHaveAttribute('aria-expanded', 'false')
  })
  test('provider details keep a disabled guard and prefer reported utilization to opaque quantities', async ({
    page,
  }) => {
    const [, account] = allowanceTargets()
    const base = { kind: 'quota_window', guarded: false, forecast: { status: 'unknown' } }
    const allowances = [
      { ...base, key: 'bucket:A', label: 'Shared quota', remaining: { value: 0, unit: 'unknown' }, used_percent: 50 },
      { ...base, key: 'weekly', label: 'Weekly (disabled)', guarded: true, condition: 'tight', used_percent: 95 },
    ]
    const target = { ...account, snapshot: { ...account.snapshot, allowances } }
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: [target] } }))
    await page.goto('/admin/providers/anthropic?view=allowance')
    const main = page.getByRole('main')
    await expect(main.getByText('Shared quota', { exact: true })).toBeVisible()
    await expect(main).toContainText('剩余 50%')
    await expect(main.getByText('每周窗口（已禁用）')).toBeVisible()
    await expect(main.getByText('耗尽时暂停此供应商', { exact: true })).toBeVisible()
    await expect(main.getByRole('progressbar', { name: /每周窗口/ })).toHaveCount(0)
  })
  test('a model outage does not change the healthy account window on the same connection', async ({ page }) => {
    const [, account, , model] = allowanceTargets()
    const target = {
      ...account,
      snapshot: {
        ...account.snapshot,
        allowances: account.snapshot.allowances.slice(0, 1),
        models: model.snapshot.models,
      },
    }
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: [target] } }))
    await page.goto('/admin/providers/allowances')
    await expect(page.getByRole('button', { name: '额度预警 1' })).toBeVisible()
    await expect(page.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', '已耗尽 0')
    await expect(page.getByRole('region', { name: /额度汇总/ })).toContainText('正常')
    await page.getByRole('list', { name: '额度矩阵' }).getByRole('link', { name: '额度', exact: true }).click()
    await expect(page.getByText('gemini-3-pro · 每日请求').locator('..')).toContainText('模型已耗尽')
    await expect(page.getByText('每周窗口', { exact: true }).locator('..')).toHaveText('每周窗口')
  })
  test.describe('mobile', () => {
    test.use({ hasTouch: true, viewport: { width: 390, height: 844 } })
    test('filters by scoped risks and never calls a model outage an account pause', async ({ page }) => {
      await page.goto('/admin/providers')
      await expect(page.getByRole('button', { name: '额度预警 2' })).toBeVisible()
      await expect(page.getByRole('button', { name: '有上游错误 2' })).toBeVisible()
      await capture(page, 'mobile-providers')
      await page.getByRole('button', { name: '筛选', exact: true }).click()
      const panel = page.getByRole('dialog', { name: '筛选' })
      await panel.getByRole('button', { name: '额度预警 2' }).click()
      await expect(panel.getByRole('button', { name: '查看 2 项' })).toBeVisible()
      await capture(page, 'state-providers-filters')
      await panel.getByRole('button', { name: '查看 2 项' }).click()
      await page.getByRole('link', { name: /模型已耗尽/ }).click()
      await expect(page.getByRole('heading', { name: '模型额度' })).toBeVisible()
      await expect(page.getByRole('main')).not.toContainText('额度暂停')
      await expect(page.getByRole('main')).not.toContainText('账户额度')
      const tab = page.getByRole('link', { name: '额度 · 额度预警' })
      await expect(tab).toHaveText('额度')
      await expect(page.getByText('gemini-3-pro · 每日请求').locator('..')).toContainText('模型已耗尽')
      await capture(page, 'state-quota-model')
      await page.getByRole('link', { name: '额度总览' }).click()
      await expect(page.getByRole('button', { name: '额度预警 2' })).toBeVisible()
      await expect(page.getByTestId('allowance-provider-google')).toContainText('gemini-3-pro')
      expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0)
      await capture(page, 'mobile-quota')
    })
  })
  test('the global overview locates model risk on the same eligible connection only', async ({ page }) => {
    await page.goto('/admin')
    const global = page.getByRole('region', { name: '额度总览' })
    await expect(global.getByRole('link')).toHaveCount(4)
    await expect(global).not.toContainText('Local Ollama')
    await global.getByRole('link', { name: /Google Gemini.*gemini-3-pro.*模型已耗尽/ }).click()
    await expect(page).toHaveURL(/allowances[?]provider=google/)
    const matrix = page.getByRole('list', { name: '额度矩阵' })
    await expect(matrix).toContainText('Google Gemini')
    await expect(matrix).not.toContainText('Anthropic')
    await expect(page.getByRole('heading', { name: /账户额度/ })).toHaveCount(0)
    await matrix.getByRole('link', { name: '额度', exact: true }).click()
    await expect(page.getByRole('heading', { name: '模型额度' })).toBeVisible()
  })
  test('shows only current connection risks and preserves eligibility across history', async ({ page }) => {
    const singles: string[] = []
    page.on('request', (request) => {
      if (request.url().includes('/provider-allowances/')) singles.push(request.method())
    })
    await page.goto('/admin/providers')
    const alert = page.getByRole('button', { name: '额度预警 2' })
    await expect(alert).toBeVisible()
    await expect(page.getByRole('row').filter({ hasText: 'Local Ollama' })).not.toContainText('额度')
    await expect(page.getByRole('row').filter({ hasText: 'OpenAI' })).toContainText('上次记录')
    await expect(page.getByRole('row').filter({ hasText: 'Anthropic' })).toContainText('剩余 12%')
    await expect(page.getByRole('button', { name: '有上游错误 2' })).toBeVisible()
    await capture(page, 'desktop-providers')
    const inputGroup = page.getByRole('group', { name: /搜索供应商/ })
    await expect(inputGroup.getByRole('textbox')).toHaveAttribute('placeholder', '搜索供应商、协议、额度状态')
    const inputBox = (await inputGroup.boundingBox())!
    const filterBox = (await page.getByRole('button', { name: '筛选', exact: true }).boundingBox())!
    const columnsBox = (await page.getByRole('button', { name: '列', exact: true }).boundingBox())!
    expect(inputBox.width).toBeGreaterThanOrEqual(270)
    expect(inputBox.width).toBeLessThanOrEqual(285)
    expect(filterBox.x - inputBox.x - inputBox.width).toBeCloseTo(6, 0)
    expect(columnsBox.x - filterBox.x - filterBox.width).toBeCloseTo(12, 0)
    expect((await alert.boundingBox())!.y + 13).toBeCloseTo(inputBox.y + inputBox.height / 2, 0)
    if (process.env.RESOURCE_SCREENSHOTS) {
      await page.emulateMedia({ colorScheme: 'light' })
      await expect(page.locator('html')).not.toHaveClass(/dark/)
      await capture(page, 'state-providers-light')
      await page.emulateMedia({ colorScheme: 'dark' })
      await expect(page.locator('html')).toHaveClass(/dark/)
    }
    await alert.click()
    await expect(page.getByText('2 / 5 项')).toBeVisible()
    await capture(page, 'state-providers-alerts')
    await page.getByRole('link', { name: /预计耗尽/ }).click()
    await expect(page.getByRole('heading', { name: '账户额度' })).toBeVisible()
    await expect(page.getByText(/预计重置时剩余 14.5%/)).toBeVisible()
    const tab = page.getByRole('link', { name: '额度 · 额度预警' })
    await expect(tab).toHaveText('额度')
    const short = page.getByRole('progressbar', { name: /5 小时窗口/ }).locator('..')
    await expect(short.getByText('5 小时窗口', { exact: true }).locator('..')).toContainText('预计耗尽')
    await expect(short).toContainText('剩余 12%')
    await expect(short).toContainText('预计今天 00:45 耗尽')
    const weekly = page.getByRole('progressbar', { name: /每周窗口/ }).locator('..')
    await expect(weekly.getByText('每周窗口', { exact: true }).locator('..')).toHaveText('每周窗口')
    await expect(weekly.getByText(/^预计.*耗尽$/)).toHaveCount(0)
    await capture(page, 'state-quota-account')
    await page.goBack()
    await expect(alert).toHaveAttribute('aria-pressed', 'true')
    await page.goForward()
    await expect(tab).toHaveAttribute('aria-current', 'page')
    await page.goto('/admin/providers/openai?view=allowance')
    await expect(page.getByText(/频率受限/)).toBeVisible()
    await expect(page.getByRole('link', { name: '额度', exact: true })).toHaveAttribute('aria-current', 'page')
    await capture(page, 'state-quota-stale')
    await page.goto('/admin/providers/local?view=allowance')
    await expect(page.getByRole('link', { name: '连接设置' })).toHaveAttribute('aria-current', 'page')
    await page.getByRole('link', { name: '成本' }).click()
    await expect(page.getByRole('heading', { name: '成本方式' })).toBeVisible()
    await expect(page.getByRole('link', { name: /额度/ })).toHaveCount(0)
    await capture(page, 'state-providers-no-quota')
    expect(singles).toEqual([])
  })
})
