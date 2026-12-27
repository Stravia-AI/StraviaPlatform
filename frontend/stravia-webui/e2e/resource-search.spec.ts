import { emptyStats } from './stats-fixtures'
import { expect, test, type Locator, type Page } from '@playwright/test'
import { prepareApp, routePage } from './prepare-app'

const providers = ['OpenAI', 'Anthropic · Claude Code Pro', 'DeepSeek', 'Google Gemini', 'Local Ollama'].map(
  (name, index) => ({
    id: ['openai', 'anthropic', 'deepseek', 'google', 'local'][index],
    name,
    vendor: ['openai', 'anthropic', 'openai-compatible', 'openai-compatible', 'openai-compatible'][index],
    channel: 'default',
    protocol: index === 1 ? 'anthropic-messages' : 'openai-compatible',
    base_url: 'https://example.invalid/v1',
    is_enabled: true,
    credential_status: 'ok',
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
    if (location.pathname.startsWith('/admin/models')) localStorage.setItem('stravia-experimental-features', 'true')
    localStorage.setItem('stravia-sidebar-state', innerWidth < 768 ? 'collapsed' : 'expanded')
  })
  await page.route('**/api/v1/**/logo', (route) => route.fulfill({ status: 404 }))
  await page.route('**/api/v1/stats/providers**', (route) => {
    const params = new URL(route.request().url()).searchParams
    const day = Number(params.get('end_at')) - Number(params.get('start_at')) === 86400000
    return route.fulfill({
      json: {
        data: providers.map((p, i) => ({
          ...emptyStats.provider,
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
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage(models) } }))
  await page.route('**/api/v1/stats/models**', (route) => {
    const params = new URL(route.request().url()).searchParams
    const day = Number(params.get('end_at')) - Number(params.get('start_at')) === 86400000
    return route.fulfill({
      json: {
        data: models.map((model, index) => ({
          ...emptyStats.model,
          model_id: model.id,
          model: model.display_name || model.model_id,
          deleted: false,
          request_count: day ? [254, 423, 146, 831, 235, 81][index] : 1000,
          currency: { kind: 'usd', symbol: '$' },
          cost: { amount: '104.93', known_count: 1, unknown_count: 0 },
        })),
      },
    })
  })
  await page.route('**/api/v1/models/claude-sonnet-4.5/target-statuses', (route) =>
    route.fulfill({
      json: { data: routePage(models[1].targets.map((t) => ({ ...t, target_id: t.id, state: 'available' }))) },
    }),
  )
  await page.route('**/api/v1/models/claude-sonnet-4.5', (route) => route.fulfill({ json: { data: models[1] } }))
  await page.route('**/api/v1/providers/anthropic/models', (route) =>
    route.fulfill({
      json: {
        data: {
          ...routePage(
            models[1].targets.map((target) => ({
              id: target.model,
              name: target.purpose_mismatch ? null : models[1].display_name,
              available: true,
              route_purposes: target.route_purposes,
              specification: target.purpose_mismatch
                ? {}
                : { limit: { context: 200000 }, modalities: { input: ['text', 'image'], output: ['text'] } },
            })),
          ),
        },
      },
    }),
  )
})

async function capture(page: Page, name: string) {
  if (name === 'desktop-providers' || name === 'desktop-models') {
    const input = page.getByRole('group', { name: /搜索模型|搜索供应商/ })
    const quick = page.getByRole('button', { name: /目标不可用 1|有上游错误 2/ })
    expect((await input.boundingBox())?.height).toBeCloseTo(32, 0)
    expect((await quick.boundingBox())?.height).toBeCloseTo(26, 0)
  }
  if (!process.env.RESOURCE_SCREENSHOTS) return
  await page.evaluate(() => document.fonts.ready)
  await page.screenshot({ path: process.env.RESOURCE_SCREENSHOTS + '/' + name + '.png', animations: 'disabled' })
}

async function rowCorners(page: Page, row: Locator) {
  await row.hover()
  // 连同行外留白一起取样，避免漏掉画在入口列表容器上的直线顶边。
  const box = (await row.boundingBox())!
  const png = await page.screenshot({
    clip: { x: box.x, y: box.y - 3, width: box.width, height: box.height + 3 },
    animations: 'disabled',
    scale: 'css',
  })
  return page.evaluate(async (data) => {
    const image = new Image()
    image.src = `data:image/png;base64,${data}`
    await image.decode()
    const canvas = document.createElement('canvas')
    canvas.width = image.width
    canvas.height = image.height
    const ctx = canvas.getContext('2d')!
    ctx.drawImage(image, 0, 0)
    const middle = Math.floor(image.width / 2)
    function rounded(y: number) {
      const line = ctx.getImageData(0, y, image.width, 1).data
      return [1, image.width - 2].map((x) => line[x * 4 + 1] !== line[middle * 4 + 1])
    }
    const above = ctx.getImageData(middle, 0, 1, 3).data
    return { top: rounded(4), bottom: rounded(image.height - 2), above: [above[1], above[5], above[9]] }
  }, png.toString('base64'))
}

for (const path of ['/projects', '/admin/projects', '/admin/providers']) {
  test(`only the outer corners of a single-row list are rounded on ${path}`, async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.route('**/api/v1/projects', (route) =>
      route.fulfill({
        json: { data: { items: [{ id: 'default', name: 'Default', is_enabled: true, api_key_count: 0 }], total: 1 } },
      }),
    )
    await page.route('**/api/v1/providers', (route) =>
      route.fulfill({ json: { data: routePage(providers.slice(0, 1)) } }),
    )
    await page.goto(path)
    const table = page.getByRole('table')
    const row = table.locator('tbody tr')
    await expect(row).toHaveCount(1)
    const { top, bottom, above } = await rowCorners(page, row)
    expect(bottom).toEqual([true, true])
    if (path === '/projects') {
      expect(top).toEqual([true, true])
      expect(new Set(above).size).toBe(1)
    } else {
      expect(top).toEqual([false, false])
      const header = await rowCorners(page, table.locator('thead'))
      expect(header.top).toEqual([true, true])
      expect(header.bottom).toEqual([false, false])
    }
  })
}

for (const width of [1440, 390]) {
  test(`highlighted rows have square internal seams at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 900 })
    await page.goto('/admin/providers')
    const rows = page.locator(width === 1440 ? 'tbody tr' : '.route-mobile-row')
    await expect(rows).toHaveCount(providers.length)
    const first = await rowCorners(page, rows.first())
    expect(first.top).toEqual([width === 390, width === 390])
    expect(first.bottom).toEqual([false, false])
    const middle = await rowCorners(page, rows.nth(1))
    expect(middle.top).toEqual([false, false])
    expect(middle.bottom).toEqual([false, false])
    const last = await rowCorners(page, rows.last())
    expect(last.top).toEqual([false, false])
    expect(last.bottom).toEqual([true, true])
  })
}

test('resource filters count other groups and retain a removable zero match', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin/models')
  const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
  const countStatus = header.getByRole('status')
  const input = page.getByRole('textbox', { name: /搜索模型/ })
  await expect(input).toBeVisible()
  await expect(countStatus).toHaveText('共 6 项')
  await expect(page.getByRole('status').filter({ hasText: '共 6 项' })).toHaveCount(1)
  await expect(page.getByRole('button', { name: '视图', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: '列', exact: true })).toHaveCount(0)
  await expect(page.getByRole('button', { name: '排序', exact: true })).toHaveCount(0)
  const unavailableChip = page.getByRole('button', { name: '目标不可用 1' })
  const partialChip = page.getByRole('button', { name: '部分可用 1' })
  const longContextChip = page.getByRole('button', { name: '≥ 200K 3' })
  await expect(unavailableChip).toBeVisible()
  await expect(partialChip).toBeVisible()
  await expect(longContextChip).toBeVisible()
  await expect(page.getByRole('button', { name: /^支持图片/ })).toHaveCount(0)
  const [unavailableBox, partialBox, longBox] = await Promise.all([
    unavailableChip.boundingBox(),
    partialChip.boundingBox(),
    longContextChip.boundingBox(),
  ])
  expect(unavailableBox!.x).toBeLessThan(partialBox!.x)
  expect(partialBox!.x).toBeLessThan(longBox!.x)
  const sonnet = page.getByRole('row', { name: /Claude Sonnet/ })
  await expect(sonnet.getByRole('cell').nth(2)).toContainText('对话推理')
  await expect(sonnet.getByRole('cell').nth(2)).toContainText('文本、图片输入')
  await expect(sonnet.getByRole('cell').nth(3)).toHaveText('423')
  await expect(sonnet).not.toContainText('近 24 小时')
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
  await expect(page.getByRole('button', { name: /^支持图片/ })).toHaveCount(0)
})

for (const width of [320, 1440]) {
  test(`IME keys and nested Escape preserve the ${width}px provider picker and its outer filter`, async ({ page }) => {
    await page.setViewportSize({ width, height: 780 })
    await page.goto('/admin/models')
    const filter = page.getByRole('button', { name: '筛选', exact: true })
    await filter.click()
    const panel = page.getByRole('dialog', { name: '筛选' })
    const service = panel.getByRole('combobox', { name: '全部供应商' })
    await service.focus()
    await service.dispatchEvent('compositionstart')
    await service.press('Escape')
    await expect(service).toBeFocused()
    await page.keyboard.insertText('anthropic')
    const candidate = page.getByRole('option', { name: /Anthropic.* 2/ })
    await expect(candidate).toBeVisible()
    await service.press('ArrowDown')
    await service.press('Enter')
    await service.press('Escape')
    await expect(candidate).toBeVisible()
    await expect(service).toHaveValue('anthropic')
    await service.dispatchEvent('compositionend', { data: 'anthropic' })
    await service.press('Escape')
    await expect(candidate).toBeHidden()
    await expect(service).toHaveValue('')
    await expect(service).toBeFocused()
    await expect(panel.getByRole('button', { name: '查看 6 项' })).toBeVisible()
    await service.press('Escape')
    await expect(panel).toBeHidden()
    await expect(filter).toBeFocused()
  })
}

test('confirming a model ID composition never chooses a catalog match or submits the draft', async ({ page }) => {
  await page.goto('/admin/models/new')
  const id = page.getByRole('combobox', { name: '模型 ID', exact: true })
  const name = page.getByRole('textbox', { name: '显示名称', exact: true })
  await name.fill('中文草稿')
  await id.fill('claude')
  const candidate = page.getByRole('option', { name: /Claude Opus/ })
  await expect(candidate).toBeVisible()
  await id.dispatchEvent('keydown', { key: 'Escape', keyCode: 229, bubbles: true })
  await expect(candidate).toBeVisible()
  await id.dispatchEvent('compositionstart')
  await id.press('Enter')
  await expect(candidate).toBeVisible()
  await expect(name).toHaveValue('中文草稿')
  await page.keyboard.insertText('自定义')
  await id.dispatchEvent('compositionend', { data: '自定义' })
  await id.press('Enter')
  await expect(id).toHaveValue('claude自定义')
  await expect(id).toBeFocused()
  await expect(page).toHaveURL(/\/models\/new$/)
})

test('matching names and IDs in different filter groups retain independent pressed states', async ({ page }) => {
  const provider = { ...providers[1], id: 'image', name: '支持图片' }
  const data = models.map((model) => ({
    ...model,
    targets: model.targets.map((target) =>
      target.provider_id === 'anthropic' ? { ...target, provider_id: provider.id } : target,
    ),
  }))
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({ json: { data: routePage([...providers, provider]) } }),
  )
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage(data) } }))
  await page.goto('/admin/models')
  const filter = page.getByRole('button', { name: '筛选', exact: true })
  await expect(filter).not.toHaveAttribute('aria-pressed')
  await filter.click()
  const panel = page.getByRole('dialog', { name: '筛选' })
  await panel.getByRole('combobox', { name: '全部供应商' }).fill('image')
  await page.getByRole('option', { name: /支持图片 2/ }).click()
  const input = panel.getByRole('group', { name: '输入能力' }).getByRole('button', { name: '支持图片 2' })
  await expect(input).toHaveAttribute('aria-pressed', 'false')
  await input.press('Space')
  await panel.getByRole('button', { name: '查看 2 项' }).click()
  await expect(panel).toBeHidden()
  const chip = (name: string) =>
    page.getByRole('group', { name, exact: true }).getByRole('button', { name: '支持图片 2' })
  await expect(chip('输入能力')).toHaveAttribute('aria-pressed', 'true')
  await chip('供应商').press('Enter')
  await expect(chip('供应商')).toHaveCount(0)
  await expect(page.getByRole('button', { name: '支持图片 4' })).toHaveAttribute('aria-pressed', 'true')
  await expect(page.getByRole('row', { name: /GPT-5.4/ })).toBeVisible()
  await expect(page.getByRole('row', { name: /DeepSeek/ })).toHaveCount(0)
})

test('a refreshed-away choice stays removable from the open filter panel', async ({ page }) => {
  const worker = { id: 'node', name: 'Node', admin_state: 'active', connection_state: 'online' }
  const pending = Promise.withResolvers<void>()
  await page.route('**/api/v1/workers', async (route) => {
    await pending.promise
    await route.fulfill({ json: { data: routePage([worker]) } })
  })
  const model = {
    ...models[0],
    targets: [
      {
        backend_kind: 'worker',
        worker_id: worker.id,
        model: 'private',
        engine_id: 'engine',
        enabled: true,
        priority: 1,
      },
    ],
  }
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([model, models[5]]) } }))
  await page.goto('/admin/models')
  await expect(page.getByRole('button', { name: '目标不可用 1' })).toBeVisible()
  await page.getByRole('button', { name: '筛选', exact: true }).click()
  const panel = page.getByRole('dialog', { name: '筛选' })
  await panel.getByRole('button', { name: '目标状态未知 1' }).click()
  await expect(panel.getByRole('button', { name: '查看 1 项' })).toBeVisible()
  pending.resolve()
  const stale = panel.getByRole('button', { name: '目标状态未知 0' })
  await expect(stale).toHaveAttribute('aria-pressed', 'true')
  await expect(panel.getByRole('button', { name: '查看 0 项' })).toBeVisible()
  await stale.press('Space')
  await expect(stale).toHaveCount(0)
  await panel.getByRole('button', { name: '查看 2 项' }).click()
  await expect(page.getByRole('row', { name: /Claude Opus/ })).toBeVisible()
})

test('model marks follow calling IDs, not display names or relay providers, at both widths', async ({ page }) => {
  const data = ['gpt-6.3-astra', 'openrouter/Claude-Sonnet-4.5', 'fast', 'gemini-3-pro'].map((model_id, index) => ({
    ...models[0],
    id: String(index),
    model_id,
    display_name: ['Writing', 'Long context', 'GPT-5.4', 'Analysis'][index],
  }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage(data) } }))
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
  const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
  const llama = page.getByRole('row', { name: /Llama 3.3/ })
  await expect(llama).toContainText('目标不可用')
  await expect(llama).not.toContainText('已启用')
  await expect(llama.getByRole('cell').nth(3)).toHaveText('81')
  await expect(llama).not.toContainText('近 24 小时')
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
  await expect(header.getByRole('status')).toHaveText('1 / 6 项')
  const sonnet = page.getByRole('row', { name: /Claude Sonnet/ })
  await sonnet.getByRole('button', { name: '复制完整值' }).click()
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe('claude-sonnet-4.5')
  await expect(page).toHaveURL(/\/admin\/models$/)
  expect(runtime).toEqual([])
  await expect(sonnet.getByRole('link')).toHaveCount(1)
  await sonnet.getByText('部分可用', { exact: true }).click()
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
  await page.getByRole('button', { name: '视图', exact: true }).click()
  await page.getByRole('menuitem', { name: '按目标可用性降序排列' }).click()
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

test('batch destinations skip the unavailable provider source without clearing the worker selection', async ({
  page,
}) => {
  await page.route('**/api/v1/workers', (route) =>
    route.fulfill({
      json: {
        data: routePage([{ id: 'node', name: 'Node', tags: [], admin_state: 'active', connection_state: 'online' }]),
      },
    }),
  )
  await page.route('**/api/v1/workers/node/models', (route) => route.fulfill({ json: { data: [] } }))
  await page.goto('/admin/models/new')
  await page.getByRole('button', { name: '批量添加', exact: true }).click()
  const source = page.getByRole('radiogroup', { name: '目标来源' })
  await expect(source.getByRole('radio', { name: '模型服务' })).toBeDisabled()
  const worker = source.getByRole('radio', { name: '执行节点' })
  await expect(worker).toBeChecked()
  for (const key of ['Home', 'ArrowUp', 'ArrowRight', 'Space']) {
    await worker.press(key)
    await expect(worker).toBeFocused()
    await expect(worker).toBeChecked()
  }
})

test('models exclude draining and reconnecting nodes from new work', async ({ page }) => {
  const workers = [
    { id: 'drain', name: 'Drain', admin_state: 'draining', connection_state: 'online' },
    { id: 'grace', name: 'Grace', admin_state: 'active', connection_state: 'reconnecting_grace' },
  ]
  await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: routePage(workers) } }))
  const data = workers.map(({ id }, index) => ({
    ...models[index],
    targets: [
      { backend_kind: 'worker', worker_id: id, model: 'private', engine_id: 'engine', enabled: true, priority: 1 },
    ],
  }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([...data, models[2]]) } }))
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
      json: {
        data: routePage([{ id: 'node', name: 'Hidden node', admin_state: 'active', connection_state: 'offline' }]),
      },
    }),
  )
  await page.route('**/api/v1/models', (route) =>
    route.fulfill({
      json: {
        data: routePage([
          { ...models[0], targets: [disabled, worker, provider] },
          { ...models[1], targets: [disabled] },
          { ...models[2], targets: [{ ...worker, worker_id: 'absent' }] },
        ]),
      },
    }),
  )
  await page.route('**/api/v1/stats/models**', (route) =>
    route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.model,
            model_id: models[1].id,
            model: models[1].display_name,
            request_count: 0,
            deleted: false,
          },
          {
            ...emptyStats.model,
            model_id: models[0].id,
            model: models[0].display_name,
            request_count: 18,
            deleted: true,
          },
        ],
      },
    }),
  )
  await page.goto('/admin/models')
  await expect(page.getByRole('button', { name: /^目标不可用|^部分可用/ })).toHaveCount(0)
  const first = page.getByRole('row', { name: /Opus/ })
  await expect(first).toContainText('后备可用 1/2')
  await expect(first.getByRole('cell').nth(3)).toHaveText('—')
  await expect(first).not.toContainText(/engine-x|Hidden node|private-engine-model|shadow|近 24 小时|\b18\b/)
  const second = page.getByRole('row', { name: /Sonnet/ })
  await expect(second.getByRole('cell').nth(3)).toHaveText('0')
  await expect(second).not.toContainText('近 24 小时')
  await expect(second).toContainText('无启用目标')
  const third = page.getByRole('row', { name: /DeepSeek/ })
  await expect(third).toContainText('目标状态未知')
  await expect(third.getByRole('cell').nth(3)).toHaveText('—')
  await page.getByRole('textbox', { name: /搜索模型/ }).fill('engine-x hidden node shadow')
  await expect(first).toBeVisible()
  await expect(second).toBeHidden()
  await page.getByRole('button', { name: '清除搜索', exact: true }).click()
  await page.setViewportSize({ width: 390, height: 844 })
  await expect(page.locator('.model-list .route-mobile-row', { hasText: 'Claude Sonnet 4.5' })).toContainText(
    '近 24 小时 0 次请求',
  )
  await expect(page.locator('.model-list .route-mobile-row', { hasText: 'Claude Opus 4.6' })).not.toContainText(
    '近 24 小时',
  )
  await expect(page.locator('.model-list .route-mobile-row', { hasText: 'DeepSeek V3.2' })).not.toContainText(
    '近 24 小时',
  )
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
  await expect(page.getByRole('button', { name: /^目标不可用/ })).toHaveCount(0)
  failed = false
  await page.getByRole('button', { name: '重试', exact: true }).click()
  await expect(llama).toContainText('目标不可用')
  await expect(page.getByRole('button', { name: '目标不可用 1' })).toBeVisible()
})

test('async model request stats sort descending first with missing last and restore hidden Status column', async ({
  page,
}) => {
  const statsGate = Promise.withResolvers<void>()
  const subset = models.slice(0, 4).map((model, index) => (index === 1 ? { ...model, is_enabled: false } : model))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage(subset) } }))
  await page.route('**/api/v1/stats/models**', async (route) => {
    await statsGate.promise
    await route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.model,
            model_id: subset[0].id,
            model: subset[0].display_name,
            deleted: false,
            request_count: 423,
          },
          {
            ...emptyStats.model,
            model_id: subset[1].id,
            model: subset[1].display_name,
            deleted: false,
            request_count: 1250,
          },
          {
            ...emptyStats.model,
            model_id: subset[2].id,
            model: subset[2].display_name,
            deleted: false,
            request_count: 0,
          },
        ],
      },
    })
  })
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin/models')

  const table = page.getByRole('table')
  async function columnIndex(heading: string) {
    const header = table.getByRole('columnheader', { name: new RegExp(heading) })
    await expect(header).toHaveText(heading)
    return header.evaluate((cell: HTMLTableCellElement) => cell.cellIndex)
  }
  for (const heading of ['模型', '目标可用性', '用途 / 输入', '上下文']) {
    await columnIndex(heading)
  }
  const requests = await columnIndex('24h 请求')
  await expect(table.getByRole('columnheader', { name: /状态/ })).toHaveCount(0)
  await expect(page.getByRole('button', { name: /^目标不可用/ })).toHaveCount(0)
  await expect(page.getByRole('button', { name: '部分可用 1' })).toBeVisible()

  const opus = table.getByRole('row', { name: /Claude Opus/ })
  const sonnet = table.getByRole('row', { name: /Claude Sonnet/ })
  const deepseek = table.getByRole('row', { name: /DeepSeek/ })
  const gpt = table.getByRole('row', { name: /GPT-5\.4/ })
  for (const row of [opus, sonnet, deepseek, gpt]) {
    await expect(row.getByRole('cell').nth(requests)).toHaveText('—')
  }
  await expect(sonnet.getByRole('cell').nth(0)).toContainText('已禁用')
  await expect(opus).not.toContainText(/已启用|已禁用/)

  statsGate.resolve()
  await expect(sonnet.getByRole('cell').nth(requests)).toHaveText('1.25K')
  await expect(opus.getByRole('cell').nth(requests)).toHaveText('423')
  await expect(deepseek.getByRole('cell').nth(requests)).toHaveText('0')
  await expect(gpt.getByRole('cell').nth(requests)).toHaveText('—')

  await table.getByRole('button', { name: '按24h 请求降序排列' }).click()
  const rows = table.getByRole('row')
  await expect(rows.nth(1)).toContainText('Claude Sonnet 4.5')
  await expect(rows.nth(2)).toContainText('Claude Opus 4.6')
  await expect(rows.nth(3)).toContainText('DeepSeek V3.2')
  await expect(rows.nth(4)).toContainText('GPT-5.4')

  await table.getByRole('button', { name: '按24h 请求升序排列' }).click()
  await expect(rows.nth(1)).toContainText('DeepSeek V3.2')
  await expect(rows.nth(2)).toContainText('Claude Opus 4.6')
  await expect(rows.nth(3)).toContainText('Claude Sonnet 4.5')
  await expect(rows.nth(4)).toContainText('GPT-5.4')

  await page.getByRole('button', { name: '视图', exact: true }).click()
  const statusCheckbox = page.getByRole('menuitemcheckbox', { name: '状态' })
  await expect(statusCheckbox).toHaveAttribute('aria-checked', 'false')
  await statusCheckbox.click()
  const status = await columnIndex('状态')
  await expect(opus.getByRole('cell').nth(status)).toContainText('已启用')
  await expect(sonnet.getByRole('cell').nth(0)).not.toContainText('已禁用')
  await expect(sonnet.getByRole('cell').nth(status)).toContainText('已禁用')

  await page.reload()
  const restoredStatus = await columnIndex('状态')
  await expect(sonnet.getByRole('cell').nth(restoredStatus)).toContainText('已禁用')

  await page.setViewportSize({ width: 390, height: 844 })
  const sonnetMobile = page.locator('.model-list .route-mobile-row', { hasText: 'Claude Sonnet 4.5' })
  const opusMobile = page.locator('.model-list .route-mobile-row', { hasText: 'Claude Opus 4.6' })
  const gptMobile = page.locator('.model-list .route-mobile-row', { hasText: 'GPT-5.4' })
  await expect(sonnetMobile).toContainText('已禁用')
  await expect(sonnetMobile).toContainText('近 24 小时 1.25K 次请求')
  await expect(opusMobile).toContainText('已启用')
  await expect(opusMobile).toContainText('近 24 小时 423 次请求')
  await expect(gptMobile).toContainText('已启用')
  await expect(gptMobile).not.toContainText('近 24 小时')
})

test.describe('touch filters', () => {
  test.use({ hasTouch: true, viewport: { width: 390, height: 844 } })
  test('provider status stays with the name without displacing actions or hiding warnings', async ({ page }) => {
    const longName = 'very-long-provider-name-'.repeat(4)
    await page.route('**/api/v1/providers', (route) =>
      route.fulfill({
        json: {
          data: routePage([
            providers[0],
            { ...providers[1], name: longName, is_enabled: false, credential_status: 'invalid' },
          ]),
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
    const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
    const input = page.getByRole('textbox', { name: /搜索模型/ })
    const llama = page.getByRole('link', { name: 'Llama 3.3 70B' })
    await expect(llama).toBeVisible()
    await expect(header.getByRole('status')).toHaveText('共 6 项')
    const partial = page.locator('.model-list .route-mobile-row', { hasText: 'Claude Sonnet 4.5' })
    await expect(partial).toContainText('部分可用 1/2')
    await expect(partial).toContainText('近 24 小时 423 次请求')
    await expect(page.locator('.model-list .route-mobile-row', { hasText: 'Llama 3.3 70B' })).toContainText('已启用')
    await expect(page.getByRole('button', { name: /^支持图片/ })).toHaveCount(0)
    await capture(page, 'mobile-models')
    await page.setViewportSize({ width: 320, height: 780 })
    await expect(partial.getByText('部分可用', { exact: true })).toBeInViewport()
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
    await page.getByRole('button', { name: '筛选', exact: true }).click()
    const panel = page.getByRole('dialog', { name: '筛选' })
    await panel.getByRole('button', { name: '支持图片 2' }).click()
    await panel.getByRole('button', { name: '查看 2 项' }).click()
    await expect(panel).toBeHidden()
    await expect(page.getByRole('button', { name: '支持图片 2' })).toHaveAttribute('aria-pressed', 'true')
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
      route.fulfill({
        json: { data: routePage(models.slice(0, 2).map((model) => ({ ...model, display_name: 'Duplicate' }))) },
      }),
    )
    await page.goto('/admin/models')
    await expect(page.getByRole('link', { name: 'Duplicate' })).toHaveCount(2)
    const copy = page.getByRole('button', { name: '复制完整值' })
    await copy.nth(1).click()
    await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe('claude-sonnet-4.5')
    await page.locator('.model-list').getByText('部分可用', { exact: true }).click()
    await expect(page).toHaveURL(/\/models\/claude-sonnet-4\.5$/)
  })
  test('provider sheet synchronizes quick filters and recovers from no match', async ({ page }) => {
    await page.route('**/api/v1/provider-allowances', (route) =>
      route.fulfill({ json: { data: routePage(allowanceTargets()) } }),
    )
    await page.goto('/admin/providers')
    const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
    const countStatus = header.getByRole('status')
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
    await expect(countStatus).toHaveText('1 / 5 项')
    await page.getByRole('button', { name: '清除搜索', exact: true }).click()
    await expect(countStatus).toHaveText('2 / 5 项')
    await page.getByRole('button', { name: '清除', exact: true }).click()
    await input.fill('no-match-42')
    await input.blur()
    const clear = page.getByRole('button', { name: '清除搜索和筛选' })
    await expect(clear).toBeVisible()
    await expect(header.getByRole('link', { name: '额度总览' })).toHaveCount(0)
    const quick = page.getByRole('button', { name: '额度预警 0' })
    await expect(quick).toBeDisabled()
    await expect(countStatus).toHaveText('0 / 5 项')
    await expect(page.getByRole('status').filter({ hasText: '0 / 5 项' })).toHaveCount(1)
    await page.evaluate(() => document.fonts.ready)
    const title = (await header.getByRole('heading', { level: 1 }).boundingBox())!
    const add = (await page.getByRole('button', { name: '添加供应商' }).boundingBox())!
    const search = (await page.getByRole('group', { name: /搜索供应商/ }).boundingBox())!
    const changes = (await page.getByRole('button', { name: '变更记录' }).boundingBox())!
    const condition = (await quick.boundingBox())!
    const count = (await countStatus.boundingBox())!
    expect(add.height).toBe(32)
    expect(search.y - add.y - add.height).toBeCloseTo(24, 0)
    expect(search.height).toBe(36)
    expect(changes.y + changes.height / 2).toBeCloseTo(search.y + search.height / 2, 0)
    expect(condition.height).toBe(32)
    expect(condition.y - search.y - search.height).toBeCloseTo(10, 0)
    expect(count.x).toBeGreaterThanOrEqual(title.x + title.width)
    expect(Math.abs(count.y + count.height / 2 - (title.y + title.height / 2))).toBeLessThan(title.height / 2)
    await capture(page, 'state-search-empty')
    await clear.click()
    await expect(countStatus).toHaveText('共 5 项')
    await expect(input).toHaveValue('')
    await expect(page.getByText('Local Ollama', { exact: true }).filter({ visible: true })).toBeVisible()
    await filter.tap()
    await panel.getByRole('button', { name: '排序', exact: true }).tap()
    await page.getByRole('menuitem', { name: '按供应商升序排列' }).tap()
    await panel.getByRole('button', { name: '查看 5 项' }).tap()
    const actions = page.getByRole('main').getByRole('button', { name: /更多操作/ })
    await expect(actions.first()).toHaveAccessibleName(/Anthropic/)
  })
})

test('provider filters use 24-hour errors and confirmed inventory counts', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin/providers')
  await expect(page.getByRole('button', { name: '多个可用模型 1' })).toHaveCount(0)
  await expect(page.getByRole('button', { name: '有上游错误 2' })).toBeVisible()
  await page.getByRole('button', { name: '筛选', exact: true }).click()
  const panel = page.getByRole('dialog', { name: '筛选' })
  await panel.getByRole('button', { name: '多个可用模型 1' }).click()
  await panel.getByRole('button', { name: '查看 1 项' }).click()
  await expect(panel).toBeHidden()
  await expect(page.getByRole('button', { name: '多个可用模型 1' })).toHaveAttribute('aria-pressed', 'true')
  await expect(page.getByRole('button', { name: '有上游错误 1' })).toBeVisible()
  await expect(page.getByText('Anthropic · Claude Code Pro', { exact: true }).filter({ visible: true })).toBeVisible()
  await expect(page.getByText('DeepSeek', { exact: true })).toHaveCount(0)
})

async function defaultEditor(page: Page) {
  const target = { ...models[1].targets[0], model_id: 'default' }
  const model = { ...models[1], id: 'default', model_id: 'default', display_name: 'Default', targets: [target] }
  await page.route('**/api/v1/models/default', (route) => route.fulfill({ json: { data: model } }))
  await page.route('**/api/v1/models/default/target-statuses', (route) =>
    route.fulfill({ json: { data: routePage([{ ...target, target_id: target.id, state: 'available' }]) } }),
  )
  return model
}

test('history restores each model list independently and keeps the editor draft until discard', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 940 })
  const model = await defaultEditor(page)
  const aliases = Array.from({ length: 18 }, (_, index) => {
    const name = ['Analysis', 'Assistant', 'Coding'][index % 3] + ' ' + Math.floor(index / 3 + 1)
    const id = name.toLowerCase().replace(' ', '-')
    return { ...model, id, model_id: id, display_name: name }
  })
  const rows = [...models, ...aliases, model]
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage(rows) } }))
  await page.route('**/api/v1/stats/models**', (route) =>
    route.fulfill({
      json: {
        data: rows.map(({ id, display_name, model_id }, i) => ({
          ...emptyStats.model,
          model_id: id,
          model: display_name || model_id,
          request_count: 117 + i * 13,
          currency: { kind: 'usd', symbol: '$' },
          cost: { amount: '12.93', known_count: 1, unknown_count: 0 },
        })),
      },
    }),
  )
  await page.goto('/admin/models')
  const back = page.getByRole('button', { name: '后退', exact: true })
  const forward = page.getByRole('button', { name: '前进', exact: true })
  const search = page.getByRole('textbox', { name: /搜索模型/ })
  const viewport = page.locator('[data-slot="data-table-viewport"] [data-scroll-area-viewport]')
  const link = page.getByRole('link', { name: 'Default', exact: true })
  const filter = page.getByRole('button', { name: '≥ 200K 21' })
  await expect(back).toBeDisabled()
  await expect(forward).toBeDisabled()
  await search.fill('Anthropic')
  await filter.click()
  await link.scrollIntoViewIfNeeded()
  const position = await viewport.evaluate((node) => node.scrollTop)
  expect(position).toBeGreaterThan(0)
  await link.click()
  const name = page.getByRole('textbox', { name: '显示名称', exact: true })
  await expect(name).toHaveValue('Default')
  await expect(back).toBeEnabled()
  await expect(forward).toBeDisabled()
  await page.mouse.move(0, 0)
  const editorX = (await back.boundingBox())!.x
  await capture(page, 'model-editor')
  await back.click()
  await expect(search).toHaveValue('Anthropic')
  await expect(filter).toHaveAttribute('aria-pressed', 'true')
  await expect.poll(() => viewport.evaluate((node) => node.scrollTop)).toBe(position)
  await expect(link).toBeInViewport()
  await expect(back).toBeDisabled()
  await expect(forward).toBeEnabled()
  await page.mouse.move(0, 0)
  expect((await back.boundingBox())!.x).toBe(editorX)
  await capture(page, 'model-list')
  await forward.click()
  await name.fill('未保存的名称')
  const crumbs = page.getByRole('navigation', { name: '面包屑导航' })
  const parent = crumbs.getByRole('link', { name: '模型', exact: true })
  const dialog = page.getByRole('alertdialog', { name: '放弃未保存的更改？' })
  for (const leave of [
    () => back.click(),
    () => page.keyboard.press('Alt+ArrowLeft'),
    () => page.goBack(),
    () => parent.click(),
    () => page.getByRole('link', { name: '项目工作区' }).click(),
    () => page.getByRole('link', { name: '取消', exact: true }).click(),
    () => page.getByRole('link', { name: '供应商', exact: true }).click(),
    async () => {
      await page.getByRole('button', { name: '个人菜单' }).click()
      await page.getByRole('menuitem', { name: '退出登录' }).click()
    },
  ]) {
    await leave()
    await dialog.getByRole('button', { name: '继续编辑' }).click()
    await expect(page).toHaveURL('/admin/models/default')
    await expect(name).toHaveValue('未保存的名称')
    await expect(forward).toBeDisabled()
  }
  await back.click()
  await dialog.getByRole('button', { name: '放弃更改' }).click()
  await expect(search).toHaveValue('Anthropic')
  await forward.click()
  await expect(name).toHaveValue('Default')
  await parent.click()
  await search.fill('DeepSeek')
  await back.click()
  await expect(name).toHaveValue('Default')
  await name.fill('向前导航草稿')
  await forward.click()
  await dialog.getByRole('button', { name: '继续编辑' }).click()
  await expect(name).toHaveValue('向前导航草稿')
  await page.keyboard.press('Alt+ArrowRight')
  await dialog.getByRole('button', { name: '放弃更改' }).click()
  await expect(search).toHaveValue('DeepSeek')
  await back.click()
  await expect(name).toHaveValue('Default')
  await back.click()
  await expect(search).toHaveValue('Anthropic')
  await expect(filter).toHaveAttribute('aria-pressed', 'true')
  await expect.poll(() => viewport.evaluate((node) => node.scrollTop)).toBe(position)
})

test.describe('touch navigation', () => {
  test.use({ hasTouch: true, viewport: { width: 900, height: 1024 } })
  test('tablet and phone keep model history, parent links, search and account reachable', async ({ page }) => {
    const model = await defaultEditor(page)
    await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([model]) } }))
    await page.goto('/admin/models')
    const bar = page.locator('.shell-titlebar')
    const crumbs = bar.getByRole('navigation')
    const back = bar.getByRole('button', { name: '后退' })
    const more = bar.getByRole('button', { name: '更多操作' })
    const search = bar.getByRole('button', { name: '跳转到页面' })
    const field = page.getByRole('textbox', { name: '显示名称', exact: true })
    await page.getByRole('link', { name: 'Default', exact: true }).tap()
    await expect(field).toHaveValue('Default')
    await expect(bar.getByRole('button', { name: '折叠导航' })).toBeVisible()
    const nav = page.getByRole('navigation', { name: '主导航' })
    await expect(nav.getByRole('link', { name: '模型', exact: true })).toHaveCSS('min-height', '32px')
    await expect(bar.getByRole('button', { name: '前进' })).toBeDisabled()
    await expect(crumbs.getByRole('link', { name: '模型', exact: true })).toBeVisible()
    await expect(crumbs).not.toContainText('全局管理')
    await expect(crumbs).toContainText('编辑')
    await expect(search).toHaveText('')
    const checkTargets = async (height: number, target: number) => {
      await expect(bar).toHaveCSS('height', `${height}px`)
      const boxes = await bar.locator('button, a').evaluateAll((nodes) =>
        nodes.map((node) => {
          const { width, height } = node.getBoundingClientRect()
          return { width, height }
        }),
      )
      for (const box of boxes) {
        expect(box.height).toBe(target)
        expect(box.width).toBeGreaterThanOrEqual(target)
      }
    }
    await checkTargets(40, 32)
    await capture(page, 'tablet-editor')
    await page.setViewportSize({ width: 390, height: 844 })
    await expect(crumbs).toHaveText('编辑模型')
    await expect(bar.getByRole('button').first()).toHaveAccessibleName('打开导航')
    await expect(bar.getByRole('button').nth(1)).toHaveAccessibleName('后退')
    await expect(back).toBeEnabled()
    await expect(bar.getByRole('button', { name: '前进' })).toHaveCount(0)
    await checkTargets(56, 44)
    await capture(page, 'phone-editor')
    await more.tap()
    const menu = page.getByRole('menu')
    const forward = menu.getByRole('menuitem', { name: '前进' })
    await expect(forward).toBeDisabled()
    await expect(menu.getByRole('menuitem', { name: '模型', exact: true })).toHaveAttribute('href', '/admin/models')
    await expect(menu.getByRole('menuitem', { name: '个人设置' })).toHaveAttribute('href', '/account')
    await page.keyboard.press('Escape')
    await back.tap()
    await expect(page).toHaveURL('/admin/models')
    await more.tap()
    await forward.tap()
    await expect(field).toHaveValue('Default')
    await field.fill('草稿')
    await more.tap()
    await menu.getByRole('menuitem', { name: '模型', exact: true }).tap()
    await page.getByRole('button', { name: '继续编辑' }).tap()
    await expect(field).toHaveValue('草稿')
    await search.tap()
    await page.getByRole('option', { name: '供应商', exact: true }).tap()
    await page.getByRole('button', { name: '放弃更改' }).tap()
    await expect(page).toHaveURL('/admin/providers')
    await more.tap()
    await menu.getByRole('menuitem', { name: '个人设置' }).tap()
    await expect(page).toHaveURL('/account')
    await bar.getByRole('button', { name: '打开导航' }).tap()
    await expect(page.getByRole('dialog').getByRole('navigation')).toBeVisible()
  })
})

test('model scrollbar stays inside the body without covering row actions', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 560 })
  await page.goto('/admin/models')
  const area = page.locator('[data-slot="data-table-viewport"]')
  const viewport = area.locator('[data-scroll-area-viewport]')
  const vertical = area.locator('[data-scroll-area-scrollbar][data-orientation="vertical"]')
  const thumb = vertical.locator('[data-scroll-area-thumb]')
  await expect(thumb).toBeVisible()
  const body = (await viewport.boundingBox())!
  const header = (await area.locator('thead').boundingBox())!
  const track = (await vertical.boundingBox())!
  const action = (await area
    .getByRole('row')
    .nth(1)
    .getByRole('button', { name: /更多操作/ })
    .boundingBox())!
  expect(track.x + track.width).toBeLessThanOrEqual(body.x + body.width + 0.5)
  expect(track.x).toBeGreaterThanOrEqual(action.x + action.width - 0.5)
  expect(track.y).toBeCloseTo(header.y + header.height, 0)

  await viewport.evaluate((node) => node.scrollTo(0, node.scrollHeight))
  await area
    .getByRole('row')
    .last()
    .getByRole('button', { name: /更多操作/ })
    .click()
  await expect(page.getByRole('menuitem', { name: '禁用模型' })).toBeVisible()
})

test('returning from a provider restores its sorted position and does not persist the query', async ({ page }) => {
  const many = Array.from({ length: 35 }, (_, i) => ({
    ...providers[1],
    id: 'example-' + i,
    name: 'Example ' + String(i).padStart(2, '0'),
  }))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(many) } }))
  await page.setViewportSize({ width: 1440, height: 700 })
  await page.goto('/admin/providers')
  const input = page.getByRole('textbox', { name: /搜索供应商/ })
  await input.fill('ＥＸＡＭＰＬＥ messages')
  await page.getByRole('button', { name: '筛选', exact: true }).click()
  const panel = page.getByRole('dialog', { name: '筛选' })
  await panel.getByRole('button', { name: '多个可用模型 35' }).click()
  await panel.getByRole('button', { name: '查看 35 项' }).click()
  await page.getByRole('button', { name: '视图', exact: true }).click()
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
        data: routePage(
          providers.map((provider) => ({
            ...provider,
            base_url: 'https://demo:excluded-userinfo@example.invalid/v1?token=excluded-query',
          })),
        ),
      },
    }),
  )
  await page.goto('/admin/providers')
  const countStatus = page
    .locator('header')
    .filter({ has: page.getByRole('heading', { level: 1 }) })
    .getByRole('status')
  const input = page.getByRole('textbox', { name: /搜索供应商/ })
  await input.fill('Claude')
  await input.fill('deepseek')
  delayed.resolve()
  await page.getByRole('button', { name: '有上游错误 1' }).click()
  await expect(input).toHaveValue('deepseek')
  await expect(countStatus).toHaveText('1 / 5 项')
  for (const term of ['excluded-userinfo', 'excluded-query']) {
    await input.fill(term)
    await expect(countStatus).toHaveText('0 / 5 项')
  }
  await input.fill('example.invalid')
  await expect(countStatus).toHaveText('2 / 5 项')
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
    kind: 'quota_window',
    guarded: false,
    used_percent: 100,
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

async function allowanceMenuItem(row: Locator) {
  await row.getByRole('button', { name: /的更多操作/ }).click()
  return row.page().getByRole('menuitem', { name: '额度', exact: true })
}

test.describe('provider allowance navigation', () => {
  test.use({ viewport: { width: 1440, height: 900 } })
  test.beforeEach(async ({ page }) => {
    await page.route('**/api/v1/provider-allowances', (route) =>
      route.fulfill({ json: { data: routePage(allowanceTargets()) } }),
    )
    await page.route('**/api/v1/providers/local/cost-plans', (route) =>
      route.fulfill({
        json: {
          data: routePage([
            {
              id: 'none',
              provider_id: 'local',
              basis: 'none',
              effective_from: Date.parse('2026-08-17T08:00:00+08:00'),
            },
          ]),
        },
      }),
    )
  })
  test('a short workspace keeps the last view option reachable and resizes from the displayed allowance width', async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1440, height: 420 })
    await page.goto('/admin/providers')
    const column = page.getByRole('columnheader', { name: /剩余额度/ })
    const handle = column.getByRole('button', { name: '调整剩余额度列宽' })
    await expect(handle).toBeVisible()
    const width = async () => (await column.boundingBox())!.width
    const start = await width()
    await handle.press('ArrowRight')
    await expect.poll(width).toBeCloseTo(start + 10, 0)
    await page.reload()
    await expect(handle).toBeVisible()
    await expect.poll(width).toBeCloseTo(start + 10, 0)
    await page.getByRole('button', { name: '视图', exact: true }).click()
    const menu = page.getByRole('menu')
    await expect(menu).toBeInViewport({ ratio: 1 })
    const status = menu.getByRole('menuitemcheckbox', { name: '状态' })
    await status.click()
    await expect(page.getByRole('columnheader', { name: /状态/ })).toHaveCount(0)
  })

  test('provider previews and details share the same countdown and precise reset hint', async ({ page }) => {
    await page.clock.setFixedTime(new Date('2026-12-15T00:00:00+08:00'))
    await page.goto('/admin/providers')
    const preview = page.getByRole('link').filter({ hasText: '2 小时后重置' })
    await preview.focus()
    await expect(page.getByRole('tooltip')).toContainText('重置时间：')
    await preview.click()
    await expect(page.getByRole('button', { name: '2 小时后重置' })).toBeVisible()
    await expect(page.getByRole('button', { name: '2 天后重置' })).toBeVisible()
  })

  test('stale shared readings keep their model and period without presenting a current reset', async ({ page }) => {
    const data = allowanceTargets()
    const window = {
      key: 'claude-weekly',
      label: 'Claude and GPT models / Weekly Limit Remaining (weekly)',
      kind: 'quota_window',
      guarded: false,
      used_percent: 25,
      reset_at: Date.parse('2026-12-17T02:00:00+08:00'),
      forecast: { status: 'unknown' },
    }
    await page.route('**/api/v1/provider-allowances', (route) =>
      route.fulfill({
        json: {
          data: routePage([
            {
              ...data[0],
              snapshot: {
                ...data[0].snapshot,
                allowances: [],
                models: [{ model: 'custom-model', allowances: [window] }],
              },
            },
          ]),
        },
      }),
    )
    await page.goto('/admin/providers')
    const row = page.getByRole('row').filter({ hasText: 'OpenAI' })
    await expect(row).toContainText('custom-model')
    await expect(row).toContainText('上次记录：75%')
    await expect(row).toContainText('Claude / GPT')
    await expect(row).toContainText('每周')
    await expect(row).not.toContainText(/重置|等待更新/)
    await expect(row.getByRole('progressbar')).toHaveCount(0)
  })
  test('keeps providers usable during eligibility lookup and retries once for the whole list', async ({ page }) => {
    const pending = Promise.withResolvers<void>()
    let fail = true
    await page.route('**/api/v1/provider-allowances', async (route) => {
      await pending.promise
      if (fail) return route.fulfill({ status: 503, json: { error: 'offline' } })
      return route.fulfill({ json: { data: routePage([]) } })
    })
    await page.goto('/admin/providers')
    const main = page.getByRole('main')
    await expect(main.locator('header').getByRole('status')).toHaveText('共 5 项')
    await expect(main).not.toContainText('无法加载供应商额度')
    pending.resolve()
    const retry = main.getByRole('button', { name: '重试' })
    await expect(retry).toHaveCount(1)
    fail = false
    await retry.click()
    await expect(retry).toBeHidden()
    await expect(main).not.toContainText('额度')
    await page.goto('/admin/allowances')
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
      route.fulfill({ json: { data: routePage(eligible ? [{ ...original, snapshot: undefined }] : []) } }),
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
    await expect(page.getByRole('main').getByRole('link', { name: '额度' })).toHaveCount(0)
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
      route.fulfill({ json: { data: routePage(data.map((t) => ({ ...t, provider_name: 'Same' }))) } }),
    )
    await page.goto('/admin/allowances')
    const cards = page.getByRole('list', { name: '额度卡片' }).locator(':scope > li')
    await expect(await allowanceMenuItem(cards.filter({ hasText: '尚未检测' }))).toHaveAttribute(
      'href',
      '/admin/providers/anthropic?view=allowance',
    )
    await page.keyboard.press('Escape')
    await expect(cards.filter({ hasText: '不可用' })).toContainText('频率受限')
    const zero = cards.filter({ hasText: '0.00 CNY' })
    await expect(zero).not.toContainText('耗尽')
    await expect(zero.getByRole('progressbar')).toHaveCount(0)
    await expect(zero).not.toContainText('重置')
    await (await allowanceMenuItem(zero)).click()
    await expect(page).toHaveURL(/deepseek[?]view=allowance/)
  })
  test('overview status and keywords share one result count and clear action', async ({ page }) => {
    await page.goto('/admin/allowances')
    await page.getByRole('button', { name: '额度预警 2' }).click()
    await page.getByRole('textbox', { name: '搜索供应商' }).fill('DeepSeek')
    await expect(page.getByText('0 / 4 项')).toBeVisible()
    await page.getByRole('button', { name: '清除搜索和筛选' }).click()
    await expect(page.getByRole('list', { name: '额度卡片' }).locator(':scope > li')).toHaveCount(4)
  })

  test('provider list filters unknown allowance independently of unchecked', async ({ page }) => {
    const data = allowanceTargets()
    data[2].snapshot.allowances = []
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: routePage(data) } }))
    await page.goto('/admin/providers')
    const countStatus = page
      .locator('header')
      .filter({ has: page.getByRole('heading', { level: 1 }) })
      .getByRole('status')
    await page.getByRole('button', { name: '筛选', exact: true }).click()
    await page.getByRole('button', { name: '未计算 1' }).click()
    await expect(countStatus).toHaveText('1 / 5 项')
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

  test('opens account controls from a card and preserves the overview sort on return', async ({ page }) => {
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
    await page.getByRole('navigation', { name: '主导航' }).getByRole('link', { name: '额度', exact: true }).click()
    const cards = page.getByRole('list', { name: '额度卡片' }).locator(':scope > li')
    await expect(cards).toHaveCount(4)
    await expect(cards.first()).toContainText('Google Gemini')
    await expect(cards.first()).toContainText('模型已耗尽')
    await expect(page.getByRole('button', { name: '额度预警 2' })).toBeVisible()
    await expect(page.getByRole('link', { name: '额度矩阵' })).toHaveCount(0)
    await expect(cards.nth(1).getByRole('table')).toHaveCount(0)
    const windows = cards.nth(1).getByRole('group', { name: '主额度' }).getByRole('listitem')
    await expect(windows).toContainText(['5 小时', '每周'])
    await expect(windows).toContainText(['12%', '31%'])
    const forecastToggle = page.getByRole('button', { name: '预计耗尽', exact: true })
    const timelineToggle = page.getByRole('button', { name: '重置时间轴', exact: true })
    await expect(forecastToggle).toHaveAttribute('aria-expanded', 'false')
    await expect(timelineToggle).toHaveAttribute('aria-expanded', 'false')
    await expect(page.getByRole('region', { name: '预计耗尽' })).toHaveCount(0)
    await expect(page.getByRole('region', { name: '重置时间轴' })).toHaveCount(0)
    await forecastToggle.click()
    await expect(forecastToggle).toHaveAttribute('aria-expanded', 'true')
    await expect(page.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', '已耗尽 0')
    await forecastToggle.click()
    await expect(page.getByRole('region', { name: '预计耗尽' })).toHaveCount(0)
    await capture(page, 'desktop-quota')
    await page.getByRole('combobox', { name: '预警优先' }).click()
    await page.getByRole('option', { name: '最早重置' }).click()
    await expect(cards.first()).toContainText('Anthropic')
    const input = page.getByRole('textbox', { name: '搜索供应商' })
    await input.fill('ＧＥＭＩＮＩ pro')
    await expect(cards).toHaveCount(1)
    await input.press('Escape')
    await expect(cards).toHaveCount(4)
    await page.getByRole('combobox', { name: '最早重置' }).click()
    await page.getByRole('option', { name: '名称' }).click()
    await expect(cards.last()).toContainText('OpenAI')
    await page.getByRole('button', { name: '额度预警 2' }).click()
    await expect(cards).toHaveCount(2)
    await page.getByRole('button', { name: '全部 4' }).click()
    await timelineToggle.click()
    await expect(timelineToggle).toHaveAttribute('aria-expanded', 'true')
    await expect(page.getByRole('region', { name: '重置时间轴' })).toBeVisible()
    expect(actions).toEqual([])
    await page.getByRole('button', { name: '全部刷新' }).click()
    await expect.poll(() => actions).toEqual(['POST', 'POST', 'POST', 'POST'])
    await expect(cards.last()).toContainText('本次刷新失败，当前显示上次成功结果。')
    await expect(page.getByText('已刷新全部供应商额度。')).toHaveCount(0)
    await expect(cards.first().getByRole('switch')).toHaveCount(0)
    await cards
      .first()
      .getByRole('link', { name: /额度详情/ })
      .click()
    await expect(page).toHaveURL('/admin/providers/anthropic?view=allowance')
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(page.getByRole('heading', { name: '账户额度' })).toBeVisible()
    await expect(page.getByRole('region', { name: '额度明细' }).getByRole('switch')).toHaveCount(2)
    await capture(page, 'state-quota-matrix')
    await page.goBack()
    await expect(page).toHaveURL('/admin/allowances')
    await expect(page.getByRole('combobox', { name: '名称' })).toBeVisible()
    await expect(cards.first()).toContainText('Anthropic')
  })
  test('locating a weekly window focuses its card reading without opening details', async ({ page }) => {
    await page.goto('/admin/allowances')
    await page.getByRole('button', { name: '重置时间轴', exact: true }).click()
    const weekly = page.getByRole('button', { name: /定位 .*每周窗口/ })
    await expect(weekly).toBeVisible()
    const targetId = await weekly.getAttribute('aria-controls')
    expect(targetId).toBeTruthy()
    await weekly.click()
    const weeklyItem = page
      .getByTestId('allowance-provider-anthropic')
      .getByRole('group', { name: '主额度' })
      .getByRole('listitem')
      .filter({ hasText: '31%' })
    await expect(weeklyItem).toContainText('每周')
    await expect(weeklyItem).toHaveAttribute('id', targetId!)
    await expect(weeklyItem).toBeFocused()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(page).toHaveURL('/admin/allowances')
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
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: routePage([target]) } }))
    await page.goto('/admin/providers/anthropic?view=allowance')
    const main = page.getByRole('main')
    await expect(main.getByText('Shared quota', { exact: true })).toBeVisible()
    await expect(main).toContainText('剩余 50%')
    await expect(main.getByText('每周窗口（已禁用）')).toBeVisible()
    await expect(main.getByRole('switch', { name: /每周窗口（已禁用）耗尽时暂停此供应商/ })).toBeChecked()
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
    await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: routePage([target]) } }))
    await page.goto('/admin/allowances')
    await expect(page.getByRole('button', { name: '额度预警 1' })).toBeVisible()
    await page.getByRole('button', { name: '预计耗尽', exact: true }).click()
    await expect(page.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', '已耗尽 0')
    await expect(page.getByRole('region', { name: /额度汇总/ })).toContainText('正常')
    await (await allowanceMenuItem(page.getByRole('list', { name: '额度卡片' }))).click()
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
      await expect(tab).toHaveText('额度 · 额度预警')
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
    await page.clock.setFixedTime(new Date('2026-12-15T00:00:00+08:00'))
    await page.goto('/admin')
    const global = page.getByRole('region', { name: '额度总览' })
    const rows = global.getByRole('row').filter({ has: page.getByRole('link') })
    await expect(rows).toHaveCount(3)
    await expect(global.getByRole('link', { name: '查看更多' })).toHaveAttribute('href', '/admin/allowances')
    const risk = rows.filter({ has: page.getByRole('link', { name: /Anthropic.*预计耗尽/ }) })
    await expect(risk.getByRole('cell', { name: '5 小时窗口', exact: true })).toBeVisible()
    await expect(risk.getByRole('cell', { name: '剩余 12%', exact: true })).toBeVisible()
    await expect(risk.getByRole('cell', { name: '重置时间 2 小时后', exact: true })).toBeVisible()
    await expect(risk.getByRole('cell', { name: '预计耗尽 今天 00:45', exact: true })).toBeVisible()
    await expect(global).not.toContainText('24.50 USD')
    await expect(global.getByRole('link', { name: /OpenAI.*旧数据/ })).toHaveAttribute(
      'href',
      '/admin/providers/openai?view=allowance',
    )
    await expect(risk.getByRole('link')).toHaveAttribute('href', '/admin/providers/anthropic?view=allowance')
    await expect(global).not.toContainText('DeepSeek')
    await expect(global).not.toContainText('Local Ollama')
    await global.getByRole('link', { name: /Google Gemini.*gemini-3-pro.*模型已耗尽/ }).click()
    await expect(page).toHaveURL('/admin/providers/google?view=allowance')
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(page.getByRole('heading', { name: /账户额度/ })).toHaveCount(0)
    await expect(page.getByRole('main')).toContainText('gemini-3-pro')
    await expect(page.getByRole('heading', { name: '模型额度' })).toBeVisible()
  })
  test('shows only current connection risks and preserves eligibility across history', async ({ page }) => {
    const singles: string[] = []
    page.on('request', (request) => {
      if (request.url().includes('/provider-allowances/')) singles.push(request.method())
    })
    await page.goto('/admin/providers')
    const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
    const countStatus = header.getByRole('status')
    const alert = page.getByRole('button', { name: '额度预警 2' })
    const errorsChip = page.getByRole('button', { name: '有上游错误 2' })
    const viewButton = page.getByRole('button', { name: '视图', exact: true })
    await expect(countStatus).toHaveText('共 5 项')
    await expect(page.getByRole('status').filter({ hasText: '共 5 项' })).toHaveCount(1)
    await expect(alert).toBeVisible()
    await expect(errorsChip).toBeVisible()
    await expect(page.getByRole('button', { name: '多个可用模型 1' })).toHaveCount(0)
    await expect(page.getByRole('button', { name: '列', exact: true })).toHaveCount(0)
    await expect(page.getByRole('button', { name: '排序', exact: true })).toHaveCount(0)
    await expect(page.getByRole('columnheader', { name: /剩余额度/ })).toHaveText('剩余额度')
    const anthropicRow = page.getByRole('row').filter({ hasText: 'Anthropic' })
    const googleRow = page.getByRole('row').filter({ hasText: 'Google Gemini' })
    await expect(page.getByRole('row').filter({ hasText: 'Local Ollama' })).not.toContainText('额度')
    await expect(page.getByRole('row').filter({ hasText: 'OpenAI' })).toContainText('上次记录')
    await expect(page.getByRole('row').filter({ hasText: 'DeepSeek' }).getByRole('progressbar')).toHaveCount(0)
    await expect(anthropicRow).toContainText('12%')
    await expect(anthropicRow).not.toContainText('剩余 12%')
    await expect(anthropicRow).toContainText('预计耗尽')
    await expect(googleRow).toContainText('0%')
    await expect(googleRow).toContainText('模型已耗尽')
    await page.evaluate(() => document.fonts.ready)
    const anthropicBar = anthropicRow.getByRole('progressbar')
    const googleBar = googleRow.getByRole('progressbar')
    await expect(anthropicBar).toBeVisible()
    await expect(googleBar).toBeVisible()
    const [anthropicBarBox, googleBarBox] = await Promise.all([anthropicBar.boundingBox(), googleBar.boundingBox()])
    expect(anthropicBarBox!.width).toBeGreaterThan(20)
    expect(Math.abs(anthropicBarBox!.x - googleBarBox!.x)).toBeLessThanOrEqual(1)
    expect(Math.abs(anthropicBarBox!.width - googleBarBox!.width)).toBeLessThanOrEqual(1)
    await capture(page, 'desktop-providers')
    const inputGroup = page.getByRole('group', { name: /搜索供应商/ })
    await expect(inputGroup.getByRole('textbox')).toHaveAttribute('placeholder', '搜索供应商、协议、额度状态')
    const inputBox = (await inputGroup.boundingBox())!
    const filterBox = (await page.getByRole('button', { name: '筛选', exact: true }).boundingBox())!
    const errorsBox = (await errorsChip.boundingBox())!
    const alertBox = (await alert.boundingBox())!
    const viewBox = (await viewButton.boundingBox())!
    const changesBox = (await page.getByRole('button', { name: '变更记录', exact: true }).boundingBox())!
    const titleBox = (await header.getByRole('heading', { level: 1 }).boundingBox())!
    const countBox = (await countStatus.boundingBox())!
    expect(inputBox.width).toBeGreaterThanOrEqual(270)
    expect(inputBox.width).toBeLessThanOrEqual(285)
    expect(filterBox.x - inputBox.x - inputBox.width).toBeCloseTo(6, 0)
    expect(errorsBox.x - filterBox.x - filterBox.width).toBeCloseTo(12, 0)
    expect(alertBox.y + alertBox.height / 2).toBeCloseTo(inputBox.y + inputBox.height / 2, 0)
    expect(viewBox.x).toBeGreaterThan(alertBox.x + alertBox.width)
    expect(changesBox.x).toBeGreaterThan(viewBox.x + viewBox.width)
    expect(viewBox.y + viewBox.height / 2).toBeCloseTo(inputBox.y + inputBox.height / 2, 0)
    expect(changesBox.y + changesBox.height / 2).toBeCloseTo(inputBox.y + inputBox.height / 2, 0)
    expect(countBox.x).toBeGreaterThanOrEqual(titleBox.x + titleBox.width)
    expect(Math.abs(countBox.y + countBox.height / 2 - (titleBox.y + titleBox.height / 2))).toBeLessThan(
      titleBox.height / 2,
    )
    await viewButton.click()
    await expect(page.getByRole('menuitem', { name: '按供应商升序排列' })).toBeVisible()
    await expect(page.getByRole('menuitemcheckbox', { name: '剩余额度' })).toBeVisible()
    await page.keyboard.press('Escape')
    if (process.env.RESOURCE_SCREENSHOTS) {
      await page.emulateMedia({ colorScheme: 'light' })
      await expect(page.locator('html')).not.toHaveClass(/dark/)
      await capture(page, 'state-providers-light')
      await page.emulateMedia({ colorScheme: 'dark' })
      await expect(page.locator('html')).toHaveClass(/dark/)
    }
    await alert.click()
    await expect(countStatus).toHaveText('2 / 5 项')
    await capture(page, 'state-providers-alerts')
    await page.getByRole('link', { name: /预计耗尽/ }).click()
    await expect(page.getByRole('heading', { name: '账户额度' })).toBeVisible()
    await expect(page.getByText(/预计重置时剩余 14.5%/)).toBeVisible()
    const tab = page.getByRole('link', { name: '额度 · 额度预警' })
    await expect(tab).toHaveText('额度 · 额度预警')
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
    const allowanceTab = page.getByRole('main').getByRole('link', { name: '额度', exact: true })
    await expect(allowanceTab).toHaveAttribute('aria-current', 'page')
    await capture(page, 'state-quota-stale')
    await page.goto('/admin/providers/local?view=allowance')
    await expect(page.getByRole('link', { name: '连接设置' })).toHaveAttribute('aria-current', 'page')
    await page.getByRole('link', { name: '成本' }).click()
    await expect(page.getByRole('heading', { name: '成本方式' })).toBeVisible()
    await expect(page.getByRole('main').getByRole('link', { name: /额度/ })).toHaveCount(0)
    await capture(page, 'state-providers-no-quota')
    expect(singles).toEqual([])
  })
})
