import { emptyStats } from './stats-fixtures'
import { expect, test, type Page } from '@playwright/test'

import { prepareApp, routePage } from './prepare-app'

const thinkingLevels = ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'] as const

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`purpose changes preserve destinations and failed drafts (${locale}, 320px)`, async ({ page }) => {
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 320, height: 800 })
    const zh = locale === 'zh-CN'
    const service = {
      id: 'purpose-provider',
      name: 'Purpose service',
      protocol: 'openai-compatible',
      base_url: 'https://example.invalid',
      use_proxy: false,
      is_enabled: true,
      model_inventory: {
        total: 2,
        available: 2,
        route_purposes: ['inference', 'image_generation'],
        in_progress: false,
        last_check: null,
      },
      created_at: '',
      updated_at: '',
    }
    const target = (model: string, enabled: boolean) => ({
      id: model,
      provider_id: service.id,
      model_id: 'legacy',
      model,
      enabled,
      priority: 17,
      first_token_timeout_ms: 45000,
      target_retry_budget: 2,
      target_cooldown_ms: 91000,
      thinking_level_map: [],
      purpose_mismatch: false,
      route_purposes: model === 'dual' ? ['inference', 'image_generation'] : ['inference'],
      created_at: '',
    })
    const saved = {
      id: 'legacy',
      model_id: 'legacy',
      display_name: 'Retained route',
      balance: 'traffic_equalization',
      purpose: 'inference',
      web_search_bound: false,
      is_enabled: true,
      supported_thinking_levels: [],
      billing: {
        mode: 'per_token',
        price: {
          input: '1',
          peak: { timezone: 'UTC', weekdays: [1], ranges: [{ start: '09:00', end: '10:00' }], multiplier: '1' },
        },
      },
      created_at: '',
      targets: [target('dual', true), target('text-only', false)],
    }
    let attempts = 0
    let body: Record<string, unknown> | undefined
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([service]) } }))
    await page.route('**/api/v1/providers/purpose-provider/models', (route) =>
      route.fulfill({
        json: {
          data: {
            ...routePage([
              {
                id: 'dual',
                name: 'Dual purpose',
                available: true,
                route_purposes: ['inference', 'image_generation'],
                specification: {},
              },
              { id: 'text-only', name: 'Text only', available: true, route_purposes: ['inference'], specification: {} },
            ]),
          },
        },
      }),
    )
    await page.route('**/api/v1/models/legacy/target-statuses', (route) =>
      route.fulfill({ json: { data: routePage([]) } }),
    )
    await page.route('**/api/v1/models/legacy', async (route) => {
      if (route.request().method() === 'GET') {
        await route.fulfill({ json: { data: saved } })
      } else {
        attempts++
        body = route.request().postDataJSON()
        if (attempts === 1)
          await route.fulfill({ status: 400, json: { error: 'Configuration changed; review and save again.' } })
        else await route.fulfill({ json: { data: { ...saved, ...body } } })
      }
    })

    await page.goto('/models/new')
    const purposeSelect = page.getByRole('combobox', { name: zh ? '用途' : 'Purpose', exact: true })
    await expect(purposeSelect).toHaveText(zh ? '对话推理' : 'Inference')
    await page.goto('/models/legacy')
    await expect(purposeSelect).toHaveText(zh ? '对话推理' : 'Inference')
    await purposeSelect.focus()
    await page.keyboard.press('Enter')
    await page.keyboard.press('ArrowDown')
    await page.keyboard.press('Enter')
    await expect(purposeSelect).toHaveText(zh ? '图片生成' : 'Image Generation')
    await purposeSelect.click()
    await expect(page.getByRole('option', { selected: true })).toHaveText(zh ? '图片生成' : 'Image Generation')
    await page.keyboard.press('Escape')
    await expect(page.getByRole('alert')).toHaveCount(0)
    await page.getByRole('button', { name: zh ? '保存模型' : 'Save model', exact: true }).click()
    await expect(page.getByRole('alert')).toContainText(zh ? '以下请求目标' : 'These destinations')
    await expect(page.getByRole('alert')).toContainText('Purpose service · text-only')
    expect(attempts).toBe(0)
    // A disabled incompatible destination still blocks switching; remove it explicitly.
    await page.getByRole('button', { name: zh ? '移除请求目标 2' : 'Remove destination 2', exact: true }).click()
    await page.locator('#route-display-name').fill('Retained failure draft')
    const timezone = page.locator('[data-price-editor] input[id$="-peak-timezone"]')
    const multiplier = page.locator('[data-price-editor] input[id$="-peak-multiplier"]')
    await timezone.fill('Invalid/Timezone')
    await multiplier.fill('0')
    await page.getByRole('button', { name: zh ? '保存模型' : 'Save model', exact: true }).click()
    await expect(page.getByRole('alert')).toContainText(zh ? '请求失败' : 'Request failed')
    await expect(purposeSelect).toHaveText(zh ? '图片生成' : 'Image Generation')
    await expect(page.locator('#route-display-name')).toHaveValue('Retained failure draft')
    await expect(page.locator('[data-slot="target-card"]')).toHaveCount(1)
    await expect(timezone).toHaveValue('Invalid/Timezone')
    await expect(multiplier).toHaveValue('0')
    await timezone.fill('UTC')
    await multiplier.fill('1')
    await page.getByRole('button', { name: zh ? '保存模型' : 'Save model', exact: true }).click()
    await expect.poll(() => attempts).toBe(2)
    expect(body?.purpose).toBe('image_generation')
    expect(body?.targets).toEqual([
      expect.objectContaining({
        provider_id: service.id,
        model: 'dual',
        priority: 17,
        first_token_timeout_ms: 45000,
        target_retry_budget: 2,
        target_cooldown_ms: 91000,
      }),
    ])
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}

test('historical model alias can repair its purpose without replacing its destination or schedule', async ({
  page,
}) => {
  const service = {
    id: 'alias-provider',
    name: 'Alias service',
    protocol: 'openai-compatible',
    base_url: 'https://example.invalid',
    use_proxy: false,
    is_enabled: true,
    model_inventory: { total: 1, available: 1, route_purposes: ['inference'], in_progress: false, last_check: null },
    created_at: '',
    updated_at: '',
  }
  const destination = {
    id: 'historical-target',
    provider_id: service.id,
    model_id: 'historical-alias',
    model: 'GLM-4.6',
    enabled: true,
    priority: 17,
    first_token_timeout_ms: 45000,
    target_retry_budget: 2,
    target_cooldown_ms: 91000,
    thinking_level_map: [],
    purpose_mismatch: true,
    route_purposes: ['inference'],
    created_at: '',
  }
  const saved = {
    id: 'historical-alias',
    model_id: 'historical-alias',
    display_name: 'Historical alias',
    balance: 'traffic_equalization',
    purpose: null,
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: [],
    targets: [destination],
  }
  let body: Record<string, unknown> | undefined
  let inventoryLoaded = false
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([service]) } }))
  await page.route('**/api/v1/providers/alias-provider/models', async (route) => {
    await route.fulfill({
      json: {
        data: {
          ...routePage([
            {
              id: 'zhipuai/glm-4.6',
              name: 'GLM-4.6',
              available: true,
              route_purposes: ['inference'],
              specification: { modalities: { input: ['text'], output: ['text'] } },
            },
          ]),
        },
      },
    })
    inventoryLoaded = true
  })
  await page.route('**/api/v1/models/historical-alias/target-statuses', (route) =>
    route.fulfill({ json: { data: routePage([]) } }),
  )
  await page.route('**/api/v1/models/historical-alias', async (route) => {
    if (route.request().method() === 'GET') await route.fulfill({ json: { data: saved } })
    else {
      body = route.request().postDataJSON()
      await route.fulfill({ json: { data: { ...saved, ...body } } })
    }
  })

  await page.goto('/models/historical-alias')
  await expect.poll(() => inventoryLoaded).toBe(true)
  await expect(page.getByRole('combobox', { name: 'Purpose', exact: true })).toHaveText('Select a purpose')
  await expect(page.locator('[data-slot="target-card"]')).toHaveCount(1)
  await page.getByRole('combobox', { name: 'Purpose', exact: true }).click()
  await page.getByRole('option', { name: 'Inference', exact: true }).click()
  await expect(page.getByText(/These destinations/)).toHaveCount(0)
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(() => body).toBeDefined()
  expect(body?.purpose).toBe('inference')
  // An unchanged destination is omitted from PATCH, preserving its original alias,
  // identity, priority, timeout, retry budget, cooldown and thinking mappings.
  expect(body).not.toHaveProperty('targets')
})

for (const [purpose, next, settings, linkLabel, blockerKind] of [
  ['web_search', 'Image Generation', 'web-search', 'Open web search settings', 'web_search'],
] as const) {
  test(`${purpose}-bound route switching exposes a rebind link and conflict dialog without losing its draft`, async ({
    page,
  }) => {
    const saved = {
      id: 'bound-route',
      model_id: 'bound-route',
      balance: 'traffic_equalization',
      purpose,
      web_search_bound: purpose === 'web_search',
      is_enabled: true,
      supported_thinking_levels: [],
      targets: [],
    }
    await page.route('**/api/v1/models/bound-route', async (route) => {
      if (route.request().method() === 'PATCH') {
        await route.fulfill({
          status: 409,
          json: {
            code: 'resource_in_use',
            error: 'Route is still in use',
            params: { blockers: [{ kind: blockerKind, id: purpose, label: 'Web Search' }] },
          },
        })
        return
      }
      await route.fulfill({ json: { data: saved } })
    })
    await page.route('**/api/v1/models/bound-route/target-statuses', (route) =>
      route.fulfill({ json: { data: routePage([]) } }),
    )
    await page.goto('/models/bound-route')
    const selector = page.getByRole('combobox', { name: 'Purpose', exact: true })
    await selector.click()
    await page.getByRole('option', { name: next, exact: true }).click()
    await page.locator('#route-display-name').fill('Unsaved switch')
    const recovery = page.getByRole('link', { name: linkLabel, exact: true })
    await expect(recovery).toHaveAttribute('href', `/admin/${settings}`)
    await expect(recovery).toBeVisible()
    await page.getByRole('button', { name: 'Save model', exact: true }).click()
    const conflictDialog = page.locator('[data-slot="resource-conflict-dialog"]')
    await expect(conflictDialog).toBeVisible()
    await expect(conflictDialog.getByRole('link', { name: 'Open', exact: true })).toHaveAttribute(
      'href',
      `/admin/${settings}`,
    )
    await conflictDialog.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(page.locator('#route-display-name')).toHaveValue('Unsaved switch')
    await expect(selector).toHaveText(next)
  })
}

for (const purpose of ['image_generation', 'audio_speech'] as const) {
  test(`${purpose} models can change purpose without a media generation binding`, async ({ page }) => {
    const saved = {
      id: 'media-route',
      model_id: 'media-route',
      balance: 'traffic_equalization',
      purpose,
      web_search_bound: false,
      is_enabled: true,
      supported_thinking_levels: [],
      targets: [],
    }
    let submitted: Record<string, unknown> | undefined
    await page.route('**/api/v1/models/media-route', (route) => {
      if (route.request().method() === 'PATCH') submitted = route.request().postDataJSON()
      return route.fulfill({ json: { data: { ...saved, ...submitted } } })
    })
    await page.route('**/api/v1/models/media-route/target-statuses', (route) =>
      route.fulfill({ json: { data: routePage([]) } }),
    )
    await page.goto('/models/media-route')
    const selector = page.getByRole('combobox', { name: 'Purpose', exact: true })
    await selector.click()
    await page.getByRole('option', { name: 'Inference', exact: true }).click()
    await expect(selector).toHaveText('Inference')
    await page.getByRole('button', { name: 'Save model', exact: true }).click()
    await expect.poll(() => submitted?.purpose).toBe('inference')
    await expect(page).toHaveURL(/\/models$/)
    await expect(page.locator('[data-slot="resource-conflict-dialog"]')).toHaveCount(0)
  })
}

async function holdRouteResponse(page: Page, url: string) {
  const requested = Promise.withResolvers<void>()
  const response = Promise.withResolvers<{ status: number; json: unknown }>()
  const finished = Promise.withResolvers<void>()
  await page.route(
    url,
    async (route) => {
      requested.resolve()
      const body = await response.promise
      const received = page.waitForEvent('requestfinished', (request) => request === route.request())
      await route.fulfill(body)
      await received
      finished.resolve()
    },
    { times: 1 },
  )
  return {
    requested: requested.promise,
    async send(json: unknown, status = 200) {
      response.resolve({ status, json })
      await finished.promise
    },
  }
}

function raceInventory(...ids: string[]) {
  return {
    data: {
      ...routePage(
        ids.map((id) => ({ id, name: id, available: true, route_purposes: ['inference'], specification: {} })),
      ),
    },
  }
}

async function prepareDestinationRace(page: Page) {
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: {
        data: routePage(
          ['A', 'B'].map((id) => ({
            id,
            name: `Provider ${id}`,
            vendor: 'openai-compatible',
            protocol: 'openai-compatible',
            channel: 'default',
            is_enabled: true,
            model_inventory: { total: 2, available: 2, route_purposes: ['inference'] },
          })),
        ),
      },
    }),
  )
  await page.route('**/api/v1/providers/*/models', (route) =>
    route.fulfill({ json: raceInventory('fresh-one', 'fresh-two') }),
  )
  await page.route('**/api/v1/providers/*/model?*', (route) =>
    route.fulfill({
      json: {
        data: {
          id: new URL(route.request().url()).searchParams.get('model_id'),
          thinking_level_map: thinkingMap(new Set(['high'])),
        },
      },
    }),
  )
}

test('destination inventories ignore late successes and failures across provider and worker switches', async ({
  page,
}) => {
  await prepareDestinationRace(page)
  await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
  await page.route('**/api/v1/workers', (route) =>
    route.fulfill({
      json: {
        data: routePage(['edge', 'local'].map((id) => ({ id, name: id, connection_state: 'online', tags: [] }))),
      },
    }),
  )
  await page.goto('/models/new')
  await page.getByRole('button', { name: 'Add destination' }).click()
  const dialog = page.getByRole('dialog', { name: 'Edit destination 1', exact: true })
  const provider = dialog.getByRole('combobox', { name: 'Destination 1 provider', exact: true })
  const choose = async (id: string) => {
    await provider.fill(`Provider ${id}`)
    await page.getByRole('option', { name: `Provider ${id}` }).click()
  }
  const a = await holdRouteResponse(page, '**/api/v1/providers/A/models')
  await choose('A')
  await a.requested
  const b = await holdRouteResponse(page, '**/api/v1/providers/B/models')
  await choose('B')
  await b.requested
  const latest = await holdRouteResponse(page, '**/api/v1/providers/A/models')
  await choose('A')
  await latest.requested
  await a.send(raceInventory('obsolete'))
  await b.send({ error: 'obsolete failure' }, 500)
  await expect(dialog.getByText('Loading models and supported features…')).toBeVisible()
  await expect(dialog).not.toContainText('obsolete failure')
  const source = dialog.getByRole('radiogroup', { name: 'Target source' })
  const worker = await holdRouteResponse(page, '**/api/v1/workers/edge/models**')
  await source.getByRole('radio', { name: 'Worker' }).click()
  const chooseWorker = async (id: string) => {
    await dialog.getByRole('combobox', { name: 'Worker', exact: true }).fill(id)
    await page.getByRole('option', { name: new RegExp(id) }).click()
  }
  await chooseWorker('edge')
  await worker.requested
  await latest.send({ error: 'wrong source' }, 500)
  await expect(dialog.getByText('Loading installed models...')).toBeVisible()
  await expect(dialog).not.toContainText('wrong source')
  const local = await holdRouteResponse(page, '**/api/v1/workers/local/models**')
  await chooseWorker('local')
  await local.requested
  const newest = await holdRouteResponse(page, '**/api/v1/workers/edge/models**')
  await chooseWorker('edge')
  await newest.requested
  const installed = (id: string) => ({
    data: [
      {
        engine_id: 'engine',
        model_id: id,
        display_name: id,
        install_state: 'ready',
        selection_policy: 'auto',
        capabilities: { supported_purposes: ['inference'] },
      },
    ],
  })
  await worker.send(installed('stale'))
  await expect(dialog.getByText('Loading installed models...')).toBeVisible()
  await newest.send(installed('installed'))
  const workerModel = dialog.getByRole('combobox', { name: 'Worker model' })
  await workerModel.click()
  await expect(page.getByRole('option', { name: /stale/ })).toHaveCount(0)
  await page.getByRole('option', { name: /installed/ }).click()
  await source.getByRole('radio', { name: 'Model service' }).click()
  await choose('A')
  const model = dialog.getByRole('combobox', { name: 'Destination 1 model', exact: true })
  await expect(model).toBeEnabled()
  await local.send({ error: 'old worker' }, 500)
  await model.click()
  await expect(page.getByRole('option', { name: 'fresh-one' })).toBeVisible()
  await expect(dialog).not.toContainText('old worker')
})

test('reopened destination keeps manual mapping while obsolete model details finish', async ({ page }) => {
  await prepareDestinationRace(page)
  await page.route('**/api/v1/models', (route) =>
    route.fulfill({ json: { data: route.request().method() === 'POST' ? { model_id: 'race' } : routePage([]) } }),
  )
  await page.goto('/models/new?provider=A&model=fresh-one')
  await page.getByRole('combobox', { name: 'Model ID', exact: true }).fill('race')
  const edit = page.getByRole('button', { name: 'Edit destination 1', exact: true })
  const dialog = page.getByRole('dialog')
  const high = dialog.getByRole('combobox', { name: 'Mapping for high', exact: true })
  const choose = async (name: string) => {
    await dialog.getByRole('combobox', { name: 'Destination 1 model', exact: true }).fill(name)
    await page.getByRole('option', { name }).click()
  }
  await edit.click({ position: { x: 4, y: 4 } })
  await expect(high).toHaveText('Map to level')
  const closed = await holdRouteResponse(page, '**/api/v1/providers/A/model?*')
  await choose('fresh-one')
  await closed.requested
  await dialog.getByRole('button', { name: 'Cancel', exact: true }).click()
  await edit.click({ position: { x: 4, y: 4 } })
  const old = await holdRouteResponse(page, '**/api/v1/providers/A/model?*')
  await choose('fresh-two')
  await old.requested
  await choose('fresh-one')
  await expect(high).toHaveText('Map to level')
  const fresh = await holdRouteResponse(page, '**/api/v1/providers/A/model?*')
  await choose('fresh-one')
  await fresh.requested
  await high.click()
  await page.getByRole('option', { name: 'Disable level' }).click()
  await dialog.getByRole('spinbutton', { name: /First token timeout/ }).fill('17')
  await old.send({ data: { thinking_level_map: thinkingMap(new Set(['low'])) } })
  await closed.send({ error: 'closed session error' }, 500)
  await expect(dialog.getByRole('button', { name: 'Confirm' })).toBeDisabled()
  await expect(dialog).not.toContainText('closed session error')
  await fresh.send({ data: { thinking_level_map: thinkingMap(new Set(['medium', 'high'])) } })
  await expect(dialog.getByRole('combobox', { name: 'Mapping for medium' })).toHaveText('Map to level')
  await expect(high).toHaveText('Disable level')
  await dialog.getByRole('button', { name: 'Confirm' }).click()
  await edit.click({ position: { x: 4, y: 4 } })
  await expect(high).toHaveText('Disable level')
  await expect(dialog.getByRole('spinbutton', { name: /First token timeout/ })).toHaveValue('17')
  await dialog.getByRole('button', { name: 'Cancel', exact: true }).click()
  const saved = page.waitForRequest(
    (request) => request.method() === 'POST' && request.url().endsWith('/api/v1/models'),
  )
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  expect((await saved).postDataJSON().targets).toMatchObject([
    {
      provider_id: 'A',
      model: 'fresh-one',
      first_token_timeout_ms: 17000,
      thinking_level_map: [{ level: 'high', control: { type: 'hidden' }, source: 'overridden' }],
    },
  ])
})

test('prefill and another destination can load independently, retry, and cancel without losing route edits', async ({
  page,
}) => {
  await prepareDestinationRace(page)
  const first = await holdRouteResponse(page, '**/api/v1/providers/A/model?*')
  await page.goto('/models/new?provider=A&model=fresh-one')
  await first.requested
  const label = page.getByLabel('Display name', { exact: true })
  await label.fill('Still my draft')
  await page.getByRole('button', { name: 'Add destination' }).click()
  const dialog = page.getByRole('dialog')
  const second = await holdRouteResponse(page, '**/api/v1/providers/B/models')
  await dialog.getByRole('combobox', { name: 'Destination 2 provider', exact: true }).click()
  await page.getByRole('option', { name: 'Provider B' }).click()
  await second.requested
  await first.send({ data: { thinking_level_map: thinkingMap(new Set(['medium'])) } })
  await expect(dialog.getByText('Loading models and supported features…')).toBeVisible()
  await second.send({ error: 'Inventory temporarily unavailable' }, 500)
  await dialog.getByRole('button', { name: 'Retry', exact: true }).click()
  await dialog.getByRole('combobox', { name: 'Destination 2 model', exact: true }).click()
  await page.getByRole('option', { name: 'fresh-two' }).click()
  await expect(dialog.getByRole('combobox', { name: 'Mapping for high' })).toHaveText('Map to level')
  await page.setViewportSize({ width: 320, height: 500 })
  await dialog.getByRole('button', { name: 'Cancel', exact: true }).click()
  const discard = page.getByRole('alertdialog')
  await discard.getByRole('button', { name: 'Keep editing' }).click()
  await expect(dialog.getByRole('combobox', { name: 'Destination 2 model', exact: true })).toHaveValue('fresh-two')
  await page.keyboard.press('Escape')
  await discard.getByRole('button', { name: 'Discard changes' }).click()
  await expect(label).toHaveValue('Still my draft')
  await expect(page.getByRole('button', { name: 'Edit destination 2' })).toHaveCount(0)
  await page.getByRole('button', { name: 'Edit destination 1', exact: true }).click({ position: { x: 4, y: 4 } })
  await expect(dialog.getByRole('combobox', { name: 'Mapping for medium' })).toHaveText('Map to level')
  await expect(dialog.getByRole('combobox', { name: 'Mapping for high' })).toHaveText('Disable level')
})

test('prefilled model metadata stays clean without erasing a user draft', async ({ page }) => {
  let holdDetails = false
  let releaseDetails!: () => void
  const detailsReady = new Promise<void>((resolve) => {
    releaseDetails = resolve
  })
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: {
        data: routePage([
          {
            id: 'prefill-provider',
            name: 'Prefill service',
            vendor: 'openai-compatible',
            channel: 'default',
            protocol: 'openai-compatible',
            base_url: 'https://prefill.example/v1',
            use_proxy: false,
            is_enabled: true,
            model_inventory: {
              total: 1,
              available: 1,
              route_purposes: ['inference'],
              in_progress: false,
              last_check: null,
            },
            created_at: '2026-08-17T00:00:00Z',
            updated_at: '2026-08-17T00:00:00Z',
          },
        ]),
      },
    }),
  )
  await page.route('**/api/v1/providers/prefill-provider/models', (route) =>
    route.fulfill({
      json: {
        data: {
          ...routePage([
            {
              id: 'prefill-model',
              name: 'Prefill model',
              available: true,
              source_kind: 'discovered',
              snapshot_state: { type: 'unregistered' },
              selection_policy: 'auto',
              route_purposes: ['inference'],
              specification: { limit: null, modalities: null },
              revision: 1,
            },
          ]),
        },
      },
    }),
  )
  await page.route('**/api/v1/providers/prefill-provider/model-capabilities?*', (route) =>
    route.fulfill({ json: { data: { context_window: null, input_modalities: [], output_modalities: [] } } }),
  )
  await page.route('**/api/v1/providers/prefill-provider/model?*', async (route) => {
    if (holdDetails) await detailsReady
    await route.fulfill({
      json: {
        data: {
          id: 'prefill-model',
          metadata: {},
          thinking_level_map: [{ level: 'high', control: { type: 'effort', value: 'high' }, source: 'generated' }],
        },
      },
    })
  })

  await page.goto('/models/new?provider=prefill-provider&model=prefill-model')
  await expect(page.locator('[data-slot="route-thinking-level"][data-level="high"]')).toHaveAttribute(
    'data-supported',
    'true',
  )
  await page.getByRole('link', { name: 'Cancel', exact: true }).click()
  await expect(page).toHaveURL(/\/models$/)
  await expect(page.getByRole('alertdialog')).toHaveCount(0)

  holdDetails = true
  await page.goto('/models/new?provider=prefill-provider&model=prefill-model')
  await page.getByLabel('Display name', { exact: true }).fill('My unsaved label')
  releaseDetails()
  await expect(page.locator('[data-slot="route-thinking-level"][data-level="high"]')).toHaveAttribute(
    'data-supported',
    'true',
  )
  await page.getByRole('link', { name: 'Cancel', exact: true }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Keep editing' }).click()
  await expect(page.getByLabel('Display name', { exact: true })).toHaveValue('My unsaved label')
})

function thinkingMap(visible: ReadonlySet<string>) {
  return thinkingLevels.map((level) => ({
    level,
    control: visible.has(level) ? { type: 'effort', value: level === 'off' ? 'none' : level } : { type: 'hidden' },
    source: 'generated',
  }))
}

test('Kiro Builder ID destination validates Sonnet 5.5 efforts against its own model declaration', async ({ page }) => {
  const modelId = 'claude-sonnet-5.5'
  const efforts = ['low', 'medium', 'high', 'xhigh', 'max']
  const provider = {
    id: 'kiro-builder',
    name: 'Kiro AWS Builder ID',
    vendor: 'kiro',
    channel: 'builder-id',
    protocol: 'kiro-generate-assistant-response-oauth',
    base_url: 'https://kiro.example',
    use_proxy: false,
    is_enabled: true,
    model_inventory: { total: 1, available: 1, route_purposes: ['inference'], in_progress: false, last_check: null },
    created_at: '',
    updated_at: '',
  }
  const saved = {
    id: 'sonnet-route',
    model_id: 'sonnet-route',
    purpose: 'inference',
    balance: 'traffic_equalization',
    is_enabled: true,
    supported_thinking_levels: efforts,
    targets: [
      {
        id: 'sonnet-target',
        model_id: 'sonnet-route',
        model: modelId,
        provider_id: provider.id,
        route_purposes: ['inference'],
        enabled: true,
        priority: 1,
        first_token_timeout_ms: 60_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        thinking_level_map: thinkingMap(new Set(efforts)),
      },
    ],
  }
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
  const summary = {
    id: modelId,
    name: 'Claude Sonnet 5.5',
    available: true,
    route_purposes: ['inference'],
    specification: { reasoning_efforts: efforts },
  }
  await page.route('**/api/v1/providers/kiro-builder/models', (route) =>
    route.fulfill({ json: { data: { ...routePage([summary]) } } }),
  )
  let update: Record<string, unknown> | undefined
  await page.route('**/api/v1/models/sonnet-route', (route) => {
    if (route.request().method() !== 'GET') update = route.request().postDataJSON()
    return route.fulfill({ json: { data: saved } })
  })

  await page.goto('/models/sonnet-route')
  await expect(page.locator('[data-slot="target-card"]')).toContainText('Claude Sonnet 5.5')
  await page.getByRole('button', { name: 'Edit destination 1' }).click()
  const dialog = page.getByRole('dialog')
  for (const effort of efforts) {
    await expect(dialog.getByRole('combobox', { name: `Upstream level for ${effort}`, exact: true })).toHaveText(effort)
  }
  const map = dialog.locator('[data-slot="thinking-map"]')
  await expect(map.getByRole('spinbutton')).toHaveCount(0)
  await expect(map.getByRole('textbox')).toHaveCount(0)
  await expect(dialog.locator('[aria-invalid="true"]')).toHaveCount(0)
  const off = dialog.getByRole('combobox', { name: 'Mapping for off', exact: true })
  await expect(off).toHaveText('Disable level')
  await off.click()
  await expect(page.getByRole('option')).toHaveText(['Map to level', 'Disable level'])
  await page.getByRole('option', { name: 'Map to level' }).click()
  // No "none" candidate on Sonnet: starting a mapping should pick the first valid effort.
  await expect(dialog.getByRole('combobox', { name: 'Upstream level for off' })).toHaveText('low')

  await page.setViewportSize({ width: 375, height: 800 })
  const low = dialog.getByRole('combobox', { name: 'Upstream level for low', exact: true })
  await low.click()
  await expect(page.getByRole('option')).toHaveText(efforts)
  await page.getByRole('option', { name: 'medium', exact: true }).click()
  await expect(low).toHaveText('medium')
  await dialog.getByRole('button', { name: 'Confirm', exact: true }).click()
  await expect(dialog).toHaveCount(0)
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect
    .poll(() => update?.targets)
    .toEqual([
      expect.objectContaining({
        model: modelId,
        thinking_level_map: expect.arrayContaining([
          { level: 'low', control: { type: 'effort', value: 'medium' }, source: 'overridden' },
        ]),
      }),
    ])
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`a migrated thinking level blocks enabling until repaired (${locale})`, async ({ page }) => {
    const zh = locale === 'zh-CN'
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: zh ? 375 : 1024, height: 900 })
    const provider = geometryProvider('thinking-provider', 'Thinking service')
    const modelId = 'binary-model'
    const generated = thinkingMap(new Set(['off', 'high']))
    const target = {
      id: 'migrated-target',
      model_id: 'migrated-route',
      model: modelId,
      provider_id: provider.id,
      enabled: false,
      priority: 1,
      first_token_timeout_ms: 60_000,
      target_retry_budget: 5,
      target_cooldown_ms: 120_000,
      route_purposes: ['inference'],
      thinking_level_map: generated.map((row) =>
        row.level === 'medium' || row.level === 'high'
          ? {
              ...row,
              control: { type: 'effort', value: row.level === 'medium' ? 'medium' : 'none' },
              source: 'overridden',
            }
          : row,
      ),
    }
    const saved = {
      id: target.model_id,
      model_id: target.model_id,
      purpose: 'inference',
      balance: 'traffic_equalization',
      is_enabled: false,
      supported_thinking_levels: [],
      targets: [target],
    }
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage([provider]) } }))
    await page.route('**/api/v1/providers/thinking-provider/models', (route) =>
      route.fulfill({
        json: {
          data: {
            ...routePage([
              {
                id: modelId,
                name: 'Binary model',
                available: true,
                route_purposes: ['inference'],
                specification: { reasoning_efforts: ['none', 'high'] },
              },
            ]),
          },
        },
      }),
    )
    await page.route('**/api/v1/models/migrated-route/target-statuses', (route) =>
      route.fulfill({ json: { data: routePage([]) } }),
    )
    await page.route('**/api/v1/models/migrated-route', (route) => route.fulfill({ json: { data: saved } }))
    await page.route('**/migrated-target/thinking-map/reset', (route) => {
      const { level } = route.request().postDataJSON()
      target.thinking_level_map = target.thinking_level_map.map((row, i) => (row.level === level ? generated[i] : row))
      return route.fulfill({ json: { data: saved } })
    })
    await page.route('**/migrated-target/thinking-map/regenerate', (route) => {
      target.thinking_level_map = generated
      return route.fulfill({ json: { data: saved } })
    })

    await page.goto('/models/migrated-route')
    const card = page.getByRole('button', { name: zh ? '编辑请求目标 1' : 'Edit destination 1', exact: true })
    await expect(card).toContainText('Binary model')
    await expect(card).toContainText(zh ? '思考映射需修改' : 'Thinking map needs a change')
    const emptyLane = page.locator('[data-slot="target-priority-connector"][data-position="empty"]')
    await card.dragTo(emptyLane)
    const dialog = page.getByRole('dialog')
    await expect(dialog).toBeVisible()
    await expect(
      page.getByText(zh ? /无法启用此请求目标.*medium/ : /Can't enable this destination.*medium/),
    ).toBeVisible()
    await expect(page.locator('[data-slot="target-lane"]')).toHaveCount(0)

    const map = dialog.locator('[data-slot="thinking-map"]')
    const kind = map.getByRole('combobox', { name: zh ? 'medium 的映射方式' : 'Mapping for medium', exact: true })
    const mapped = zh ? '映射到上游等级' : 'Map to level'
    const hidden = zh ? '关闭此等级' : 'Disable level'
    const effort = map.getByRole('combobox', { name: zh ? 'medium 的上游等级' : 'Upstream level for medium' })
    await expect(kind).toHaveText(mapped)
    await expect(effort).toHaveText('medium')
    await expect(effort).toHaveAttribute('aria-invalid', 'true')
    expect(await effort.evaluate((node) => getComputedStyle(node).borderColor)).not.toEqual(
      await kind.evaluate((node) => getComputedStyle(node).borderColor),
    )
    await expect(effort).toHaveAccessibleDescription(
      zh ? /none.*high.*重置此行.*关闭此等级/ : /none.*high.*reset the row.*disable this level/,
    )
    const heading = dialog.getByRole('heading', { name: zh ? '思考等级映射' : 'Thinking Level Map' })
    await heading.locator('..').getByRole('button').click()
    await expect(page.locator('[data-slot="tooltip-content"]')).toContainText(
      zh ? '客户端请求的各个思考等级' : 'each level a client requests',
    )
    await kind.click()
    await expect(page.getByRole('option')).toHaveText([mapped, hidden])
    await page.keyboard.press('Escape')
    expect(await map.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBe(true)
    expect(await kind.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBe(true)

    await effort.click()
    await expect(page.getByRole('option')).toHaveText(['none', 'high'])
    await page.getByRole('option', { name: 'high', exact: true }).click()
    await expect(effort).toHaveText('high')
    await expect(effort).not.toHaveAttribute('aria-invalid', 'true')
    await dialog.getByRole('button', { name: zh ? '确定' : 'Confirm', exact: true }).click()
    await card.dragTo(emptyLane)
    await expect(page.locator('[data-slot="target-lane"]')).toContainText('Binary model')
    await expect(dialog).toHaveCount(0)

    // Reset saves just one row. Cancel doesn't roll it back or clear the other saved override.
    await card.click()
    await map.getByRole('button', { name: zh ? '重置此行: medium' : 'Reset row: medium' }).click()
    await expect(kind).toHaveText(hidden)
    await dialog.getByRole('button', { name: zh ? '取消' : 'Cancel', exact: true }).click()
    await card.click()
    await expect(kind).toHaveText(hidden)
    const high = map.getByRole('combobox', { name: zh ? 'high 的上游等级' : 'Upstream level for high' })
    await expect(high).toHaveText('none')
    await expect(map.getByText(zh ? '已覆盖' : 'Overridden', { exact: true })).toHaveCount(1)
    await dialog.getByRole('button', { name: zh ? '重新生成映射' : 'Regenerate map' }).click()
    await expect(high).toHaveText('high')
    await expect(map.getByText(zh ? '已覆盖' : 'Overridden', { exact: true })).toHaveCount(0)
  })
}

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  // Unlisted provider inventories are empty lists, not the generic API array used by prepareApp.
  await page.route('**/api/v1/providers/*/models', (route) => route.fulfill({ json: { data: { ...routePage([]) } } }))
})

test('Models table fits the desktop content width without horizontal scrolling', async ({ page }) => {
  await page.setViewportSize({ width: 1279, height: 800 })
  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          {
            id: 'codex',
            name: 'Codex',
            vendor: 'openai-codex',
            channel: 'codex',
            protocol: 'open-responses',
            base_url: 'https://codex.example/v1',
            use_proxy: false,
            is_enabled: true,
            created_at: '2026-08-17T00:00:00Z',
            updated_at: '2026-08-17T00:00:00Z',
          },
        ]),
      },
    })
  })
  await page.route('**/api/v1/models', async (route) => {
    await route.fulfill({
      json: {
        data: routePage(
          ['grok-4.6', 'gpt-5.6-sol', 'gpt-5.6-luna'].map((modelId) => ({
            id: modelId,
            model_id: modelId,
            display_name: modelId === 'gpt-5.6-sol' ? 'GPT 5.6 Sol' : null,
            balance: 'weighted',
            purpose: 'inference',
            web_search_bound: false,
            is_enabled: modelId !== 'gpt-5.6-luna',
            targets: [
              {
                id: `${modelId}-target`,
                model_id: modelId,
                provider_id: 'codex',
                model: modelId,
                route_purposes: ['inference'],
                enabled: true,
                priority: 1,
              },
              ...(modelId === 'gpt-5.6-sol'
                ? [
                    {
                      id: `${modelId}-disabled-target`,
                      model_id: modelId,
                      provider_id: 'codex',
                      model: 'disabled-shadow-model',
                      route_purposes: ['inference'],
                      enabled: false,
                      priority: 0,
                    },
                  ]
                : []),
            ],
          })),
        ),
      },
    })
  })
  await page.goto('/models')
  const header = page.locator('header').filter({ has: page.getByRole('heading', { level: 1 }) })
  await expect(header.getByRole('status')).toHaveText('3 total')
  await expect(page.getByRole('button', { name: 'View', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Columns', exact: true })).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Sort', exact: true })).toHaveCount(0)
  const tableContainer = page.locator('[data-slot="table-container"]')
  await expect(tableContainer).toBeVisible()
  for (const heading of ['Model', 'Target availability', 'Purpose / input', '24h requests', 'Context']) {
    await expect(tableContainer.getByRole('columnheader', { name: heading })).toHaveText(heading)
  }
  await expect(tableContainer.getByRole('columnheader', { name: 'Status' })).toHaveCount(0)
  await expect(tableContainer.getByText('GPT 5.6 Sol', { exact: true })).toBeVisible()
  await expect(tableContainer.getByText('gpt-5.6-sol', { exact: true })).toBeVisible()
  await expect(tableContainer.getByText('grok-4.6', { exact: true })).toHaveCount(2)
  await expect(tableContainer.getByText('disabled-shadow-model', { exact: true })).toHaveCount(0)
  const rows = tableContainer.getByRole('row')
  const cells = rows.nth(1).getByRole('cell')
  await expect(cells.nth(0)).toContainText('GPT 5.6 Sol')
  await expect(cells.nth(0)).toContainText('gpt-5.6-sol')
  await expect(cells.nth(0)).not.toContainText(/Enabled|Disabled/)
  await expect(cells.nth(3)).toHaveText('—')
  await expect(rows.nth(1)).toContainText('Inference')
  await expect(rows.nth(1)).toContainText('Targets available')
  await expect(rows.nth(1)).not.toContainText('Codex')
  await expect(rows.nth(1)).not.toContainText('Enabled')
  await expect(rows.nth(1)).not.toContainText('disabled-shadow-model')
  await expect(rows.nth(2).getByRole('cell').nth(0)).toContainText('gpt-5.6-luna')
  await expect(rows.nth(2).getByRole('cell').nth(0)).toContainText('Disabled')
  await expect(rows.nth(3)).toContainText('grok-4.6')
  expect(await tableContainer.evaluate((element) => element.scrollWidth)).toBeLessThanOrEqual(
    await tableContainer.evaluate((element) => element.clientWidth),
  )

  await page.getByRole('button', { name: 'View', exact: true }).click()
  await page.getByRole('menuitemcheckbox', { name: 'Status' }).click()
  await expect(tableContainer.getByRole('columnheader', { name: 'Status' })).toHaveText('Status')
  await expect(rows.nth(1).getByRole('cell').nth(5)).toContainText('Enabled')
  await expect(rows.nth(2).getByRole('cell').nth(0)).not.toContainText('Disabled')
  await expect(rows.nth(2).getByRole('cell').nth(5)).toContainText('Disabled')
})

for (const { width, locale } of [
  { width: 1440, locale: 'en-US' },
  { width: 390, locale: 'en-US' },
  { width: 320, locale: 'zh-CN' },
]) {
  test(`Model list search includes fallback destinations (${locale}, ${width}px)`, async ({ page }) => {
    const zh = locale === 'zh-CN'
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width, height: 800 })
    await page.route('**/api/v1/providers', (request) =>
      request.fulfill({
        json: {
          data: routePage([
            { id: 'primary-service', name: 'Primary service', is_enabled: true },
            { id: 'reserve-provider-id', name: 'Reserve service', is_enabled: true },
          ]),
        },
      }),
    )
    const target = (provider: string, model: string, name: string, priority: number) => ({
      id: `${provider}-${model}`,
      model_id: 'internal-writing-route',
      provider_id: provider,
      model,
      model_name: name,
      route_purposes: ['inference'],
      enabled: true,
      priority,
      thinking_level_map: [],
    })
    await page.route('**/api/v1/models', (request) =>
      request.fulfill({
        json: {
          data: routePage([
            {
              id: 'internal-writing-route',
              model_id: 'writing-client',
              display_name: 'Writing assistant',
              purpose: 'inference',
              web_search_bound: false,
              balance: 'traffic_equalization',
              is_enabled: true,
              targets: [
                target('primary-service', 'primary-upstream', 'Primary model', 10),
                target('reserve-provider-id', 'reserve-upstream', 'Hidden fallback model', 0),
              ],
            },
            {
              id: 'internal-art-route',
              model_id: 'art-client',
              display_name: 'Art studio',
              purpose: 'image_generation',
              web_search_bound: false,
              balance: 'traffic_equalization',
              is_enabled: false,
              targets: [],
            },
          ]),
        },
      }),
    )

    await page.goto('/models')
    const results = page.locator(width >= 768 ? '.route-desktop-table' : '.route-mobile-list')
    const search = page.getByRole('textbox', { name: zh ? /^搜索模型/ : /^Search models/ })
    await expect(search).toBeVisible()
    await expect(results.getByText('Writing assistant', { exact: true })).toBeVisible()
    await expect(results.getByText('Art studio', { exact: true })).toBeVisible()
    await expect(results.getByText(zh ? '图片生成' : 'Image Generation', { exact: true })).toBeVisible()
    // 后备层没有在行内列出，仍应可通过模型与供应商定位所属 Route。
    await expect(results).not.toContainText('Hidden fallback model')
    await expect(results).not.toContainText('Reserve service')
    for (const query of [
      '  WRITING ASSISTANT  ',
      '  Ｗｒｉｔｉｎｇ\u3000RESERVE-upstream  ',
      'writing-client',
      'internal-writing-route',
      'reserve-upstream',
      'Hidden fallback model',
      'Reserve service',
      'reserve-provider-id',
      zh ? '已启用' : 'Enabled',
      zh ? '对话推理' : 'Inference',
    ]) {
      await search.fill(query)
      await expect(results.getByText('Writing assistant', { exact: true })).toBeVisible()
      await expect(results.getByText('Art studio', { exact: true })).toHaveCount(0)
    }
    await search.fill(zh ? '已禁用' : 'Disabled')
    await expect(results.getByText('Art studio', { exact: true })).toBeVisible()
    await expect(results.getByText('Writing assistant', { exact: true })).toHaveCount(0)
    await search.fill('__no_model_matches__')
    await expect(page.getByRole('button', { name: zh ? '清除搜索和筛选' : 'Clear search and filters' })).toBeVisible()
    await expect(page.getByRole('link', { name: zh ? '添加模型' : 'Add model', exact: true })).toBeVisible()
    await search.fill('reserve-upstream')

    // 两种响应式布局切换时保留查询和结果。
    const nextWidth = width >= 768 ? 320 : 1440
    await page.setViewportSize({ width: nextWidth, height: 800 })
    await expect(search).toHaveValue('reserve-upstream')
    const resizedResults = page.locator(nextWidth >= 768 ? '.route-desktop-table' : '.route-mobile-list')
    await expect(resizedResults.getByText('Writing assistant', { exact: true })).toBeVisible()
    await expect(resizedResults.getByText('Art studio', { exact: true })).toHaveCount(0)
    await search.fill('')
    await expect(resizedResults.getByText('Writing assistant', { exact: true })).toBeVisible()
    await expect(resizedResults.getByText('Art studio', { exact: true })).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}

test('Model destinations summarize the preferred layer across any number of layers', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 800 })
  const provider = (id: string, name: string, extra: Record<string, unknown> = {}) => ({
    id,
    name,
    protocol: 'open-responses',
    base_url: `https://${id}.example/v1`,
    use_proxy: false,
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
    ...extra,
  })
  const target = (providerId: string, model: string, priority: number, modelName: string | null = null) => ({
    id: `${providerId}-${model}-${priority}`,
    model_id: 'route',
    provider_id: providerId,
    model,
    model_name: modelName,
    route_purposes: ['inference'],
    enabled: true,
    priority,
    thinking_level_map: [],
  })
  const route = (modelId: string, targets: object[]) => ({
    id: modelId,
    model_id: modelId,
    display_name: null,
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    targets,
  })
  await page.route('**/api/v1/providers', (request) =>
    request.fulfill({
      json: {
        data: routePage([
          provider('codex', 'OpenAI Codex'),
          provider('zhipu', 'Zhipu'),
          provider('claude', 'Claude', { credential_status: 'invalid' }),
        ]),
      },
    }),
  )
  await page.route('**/api/v1/models', (request) =>
    request.fulfill({
      json: {
        data: routePage([
          route('a-layered', [
            target('codex', 'gpt-6-luna', 10, 'GPT-6-Luna'),
            target('zhipu', 'glm-5.3', 0),
            target('claude', 'claude-x', 0),
          ]),
          route('b-skipped', [
            target('claude', 'claude-x', 30),
            target('claude', 'claude-y', 20),
            target('codex', 'gpt-6-luna', 10, 'GPT-6-Luna'),
            target('zhipu', 'glm-5.3', 0, 'GLM 5.3'),
          ]),
          route('c-balanced', [target('codex', 'gpt-6-luna', 0), target('zhipu', 'glm-5.3', 0)]),
          route('d-dead', [target('claude', 'claude-x', 0)]),
        ]),
      },
    }),
  )

  await page.goto('/models')
  const rows = page.locator('[data-slot="table-container"]').getByRole('row')
  await expect(rows.nth(1)).toContainText('Partially available 2/3')
  await expect(rows.nth(2)).toContainText('Fallback available 2/4')
  await expect(rows.nth(3)).toContainText('Targets available 2/2')
  await expect(rows.nth(4)).toContainText('Targets unavailable')
  await expect(rows.nth(4)).toContainText('Credential invalid: 1')
  await expect(rows.nth(4)).not.toContainText(/Enabled|Disabled/)
  await expect(page.getByRole('table')).not.toContainText(/GPT-6-Luna|OpenAI Codex|Zhipu|claude-x/i)
})

test('Mobile model links preserve new-tab navigation and keep row actions independent', async ({ page, context }) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: {
        data: routePage([
          {
            id: 'mobile-provider',
            name: 'Mobile provider',
            vendor: 'openai-codex',
            channel: 'codex',
            protocol: 'open-responses',
            base_url: 'https://mobile.example/v1',
            use_proxy: false,
            is_enabled: true,
            created_at: '2026-08-17T00:00:00Z',
            updated_at: '2026-08-17T00:00:00Z',
          },
        ]),
      },
    }),
  )
  await page.route('**/api/v1/models', (route) =>
    route.fulfill({
      json: {
        data: routePage([
          {
            id: 'mobile-route',
            model_id: 'mobile-model',
            display_name: 'Mobile model',
            balance: 'traffic_equalization',
            purpose: 'inference',
            web_search_bound: false,
            is_enabled: true,
            targets: [],
          },
        ]),
      },
    }),
  )
  await page.goto('/models')
  const modelLink = page.getByRole('link', { name: /^Mobile model/ })
  await expect(modelLink).toBeVisible()
  await page.getByRole('button', { name: 'More actions for Mobile model', exact: true }).click()
  await expect(page.getByRole('menuitem', { name: 'Disable model', exact: true })).toBeVisible()
  await expect(page).toHaveURL(/\/models$/)
  await page.keyboard.press('Escape')

  await context.route('**/api/v1/auth/state', (route) =>
    route.fulfill({
      json: { mode: 'server', authenticated: true, setup_authorized: false, username: 'playwright-admin' },
    }),
  )
  const href = await modelLink.getAttribute('href')
  expect(href).toBe('/admin/models/mobile-model')
  const opened = await context.newPage()
  await prepareApp(opened)
  await opened.goto(href!)
  await expect(opened).toHaveURL(/\/models\/mobile-model$/)
  await expect(page).toHaveURL(/\/models$/)
  await opened.close()

  await modelLink.focus()
  await page.keyboard.press('Enter')
  await expect(page).toHaveURL(/\/models\/mobile-model$/)
})

for (const result of ['unchanged', 'failed'] as const) {
  test(`Model editor settles when providers finish last and detail is ${result}`, async ({ page }) => {
    const model = {
      id: 'record',
      model_id: 'cached',
      display_name: 'Cached model',
      purpose: 'inference',
      balance: 'traffic_equalization',
      is_enabled: false,
      targets: [],
    }
    const providers = { data: routePage([geometryProvider('geo', 'Geo')]) }
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: providers }))
    const pending = await holdRouteResponse(page, '**/api/v1/providers')
    await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([model]) } }))
    const url = '**/api/v1/models/cached'
    await page.route(url, (route) => route.fulfill({ json: { data: model } }))
    await page.goto('/models')
    await pending.requested
    const link = page.getByRole('link', { name: /^Cached model/ })
    const enabled = page.getByRole('switch', { name: 'Enabled', exact: true })
    // 首次读取填充详情缓存，但不放行供应商；再次进入仍须等待本次读取。
    const first = await holdRouteResponse(page, url)
    await link.click()
    await first.requested
    await first.send({ data: model })
    await page.goBack()
    const second = await holdRouteResponse(page, url)
    await link.click()
    await second.requested
    if (result === 'failed') {
      const retry = await holdRouteResponse(page, url)
      const failure = { message: 'Route unavailable' }
      await second.send(failure, 503)
      await retry.requested
      await retry.send(failure, 503)
    } else {
      await second.send({ data: model })
    }
    await expect(enabled).toHaveCount(0)
    await pending.send(providers)
    if (result === 'failed') {
      await expect(page.getByRole('heading', { name: 'Models could not be loaded.' })).toBeVisible()
      await page.getByRole('button', { name: 'Retry', exact: true }).click()
    }
    await expect(enabled).toBeVisible()
    await expect(enabled).not.toBeChecked()
  })
}

for (const order of ['cached', 'late GET', 'pending PATCH'] as const) {
  test(`Model editor waits for the disabled snapshot (${order})`, async ({ page }) => {
    const model = {
      id: 'record',
      model_id: 'cached',
      display_name: 'Cached model',
      purpose: 'inference',
      balance: 'traffic_equalization',
      is_enabled: true,
      targets: [],
    }
    await page.route('**/api/v1/providers', (route) =>
      route.fulfill({ json: { data: routePage([geometryProvider('geo', 'Geo')]) } }),
    )
    await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([model]) } }))
    const url = '**/api/v1/models/cached'
    const updates: unknown[] = []
    const releasePatch = Promise.withResolvers<void>()
    const releaseOldRead = Promise.withResolvers<void>()
    const oldRead = Promise.withResolvers<void>()
    const oldSent = Promise.withResolvers<void>()
    let holdFirstRead = order === 'late GET'
    const reads: boolean[] = []
    await page.route(url, async (route) => {
      if (route.request().method() === 'PATCH') {
        const patch = route.request().postDataJSON()
        updates.push(patch)
        if (order === 'pending PATCH' && updates.length === 1) await releasePatch.promise
        Object.assign(model, patch)
      } else {
        reads.push(model.is_enabled)
        if (holdFirstRead) {
          holdFirstRead = false
          const snapshot = { ...model }
          oldRead.resolve()
          await releaseOldRead.promise
          await route.fulfill({ json: { data: snapshot } })
          oldSent.resolve()
          return
        }
      }
      return route.fulfill({ json: { data: model } })
    })
    await page.goto('/models')
    const link = page.getByRole('link', { name: /^Cached model/ })
    const aborted =
      order === 'late GET'
        ? page.waitForEvent('requestfailed', (request) => request.url().endsWith('/api/v1/models/cached'))
        : undefined
    await link.click()
    const enabled = page.getByRole('switch', { name: 'Enabled', exact: true })
    if (order === 'late GET') {
      await oldRead.promise
      await page.goBack()
      await aborted
    } else {
      await expect(enabled).toBeChecked()
      await page.getByRole('link', { name: 'Cancel', exact: true }).click()
    }
    await page.getByRole('button', { name: 'More actions for Cached model' }).click()
    await page.getByRole('menuitem', { name: 'Disable model', exact: true }).click()
    await expect.poll(() => updates).toEqual([{ is_enabled: false }])
    if (order !== 'pending PATCH') {
      await page.getByRole('button', { name: 'More actions for Cached model' }).click()
      await expect(page.getByRole('menuitem', { name: 'Enable model', exact: true })).toBeEnabled()
      await page.keyboard.press('Escape')
    }
    const pending = await holdRouteResponse(page, url)
    let requestedBeforeCommit = false
    void pending.requested.then(() => {
      requestedBeforeCommit = model.is_enabled
    })
    await link.click()
    await expect(page).toHaveURL(/\/models\/cached$/)
    if (order === 'late GET') {
      releaseOldRead.resolve()
      await oldSent.promise
    }
    if (order === 'pending PATCH') {
      await expect(enabled).toHaveCount(0)
      releasePatch.resolve()
    }
    await pending.requested
    await expect(enabled).toHaveCount(0)
    expect(requestedBeforeCommit).toBe(false)
    expect(reads).toEqual([true])
    await pending.send({ data: model })
    await expect(enabled).toBeVisible()
    await expect(enabled).not.toBeChecked()
    await page.getByLabel('Display name', { exact: true }).fill('Renamed')
    await page.getByRole('button', { name: 'Save model', exact: true }).click()
    await expect.poll(() => updates[1]).toMatchObject({ display_name: 'Renamed', is_enabled: false })
  })
}

test('Model Route curl always includes the selected API Key', async ({ page }) => {
  await page.route('**/api/v1/projects/project-gpt/models', async (route) => {
    await route.fulfill({
      json: {
        data: [
          {
            id: 'model-gpt',
            model_id: 'gpt-5.4',
            display_name: 'GPT 5.4',
            balance: 'priority',
            purpose: 'inference',
            web_search_bound: false,
            target_provider: 'provider',
            target_model: 'gpt-5.4',
            is_enabled: true,
            created_at: '2026-08-05T00:00:00Z',
            targets: [],
          },
        ],
      },
    })
  })
  await page.route('**/api/v1/projects/project-gpt', async (route) => {
    await route.fulfill({
      json: {
        data: { id: 'project-gpt', name: 'GPT', is_enabled: true, allow_all_models: false, model_ids: ['model-gpt'] },
      },
    })
  })
  await page.route('**/api/v1/api-keys?project_id=project-gpt', async (route) => {
    await route.fulfill({
      json: {
        data: {
          items: [
            {
              id: 'key-gpt',
              key: 'sk-test-secret',
              name: 'GPT key',
              is_enabled: true,
              project_id: 'project-gpt',
              transparent_injection_enabled: false,
            },
          ],
          total: 1,
        },
      },
    })
  })

  const revealed = `fixture-${crypto.randomUUID()}`
  await page.route('**/api/v1/api-keys/key-gpt/reveal?project_id=project-gpt', (route) =>
    route.fulfill({ json: { data: { key: revealed } } }),
  )
  await page.goto('/projects/project-gpt/connect')
  await page.getByRole('tab', { name: 'Code' }).click()
  await page.getByRole('combobox', { name: 'Model' }).click()
  await page.getByRole('option', { name: 'gpt-5.4' }).click()
  await page.getByRole('tab', { name: 'cURL' }).click()

  const generatedRequest = page.locator('pre.route-code-plane')
  await expect(generatedRequest).toContainText('Authorization')
  await expect(generatedRequest).toContainText(revealed)
  await expect(generatedRequest).toContainText('gpt-5.4')
  await expect(page.getByRole('button', { name: 'Copy', exact: true })).toBeEnabled()
})

test('Model Route editor omits API Key and payload toggles', async ({ page }) => {
  await page.setViewportSize({ width: 1089, height: 612 })
  const model = {
    id: 'model-gpt',
    model_id: 'gpt-5.4',
    display_name: 'Team GPT',
    balance: 'priority',
    purpose: 'inference',
    web_search_bound: false,
    target_provider: 'provider',
    target_model: 'gpt-5.4',
    is_enabled: true,
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      {
        id: 'target-gpt',
        model_id: 'model-gpt',
        provider_id: 'provider',
        model: 'gpt-5.4',
        route_purposes: ['inference'],
        weight: 100,
        priority: 1,
        created_at: '2026-08-17T00:00:00Z',
      },
    ],
  }
  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          {
            id: 'provider',
            name: 'Provider',
            vendor: 'openai-compatible',
            channel: 'default',
            protocol: 'openai-compatible',
            base_url: 'https://provider.example/v1',
            use_proxy: false,
            is_enabled: true,
            model_inventory: {
              total: 3,
              available: 3,
              route_purposes: ['inference'],
              in_progress: false,
              last_check: null,
            },
            created_at: '2026-08-17T00:00:00Z',
            updated_at: '2026-08-17T00:00:00Z',
          },
        ]),
      },
    })
  })
  await page.route('**/api/v1/models', async (route) => {
    await route.fulfill({ json: { data: routePage([model]) } })
  })
  await page.route('**/api/v1/models/gpt-5.4', async (route) => {
    await route.fulfill({ json: { data: model } })
  })

  await page.route('**/api/v1/stats/models**', (route) =>
    route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.model,
            model_id: model.id,
            deleted: false,
            model: model.model_id,
            currency: { kind: 'usd', symbol: '$' },
            cost: { amount: '7.25', known_count: 1, unknown_count: 0 },
            billing: { amount: '14.50', known_count: 1, unknown_count: 0 },
          },
        ],
      },
    }),
  )
  await page.route('**/api/v1/projects/team', (route) =>
    route.fulfill({
      json: {
        data: {
          id: 'team',
          name: 'Team',
          description: '',
          is_default: false,
          is_enabled: true,
          allow_all_models: true,
          model_ids: [],
          feature_overrides: {},
          api_key_count: 0,
          created_at: '',
          updated_at: '',
        },
      },
    }),
  )
  await page.goto('/projects/team')
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  await navigation.getByRole('link', { name: 'Global administration' }).click()
  await navigation.getByRole('link', { name: 'Models', exact: true }).click()
  await expect(page.getByRole('link', { name: 'Edit' })).toHaveCount(0)
  const modelLink = page.getByRole('main').getByRole('link', { name: 'Team GPT', exact: true })
  await expect(modelLink).toHaveAttribute('href', '/admin/models/gpt-5.4')
  await modelLink.click()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Team GPT')
  await expect(page.getByRole('heading', { name: 'Edit model' })).toHaveCount(0)
  const editModelId = page.getByRole('combobox', { name: 'Model ID', exact: true })
  const editDisplayName = page.getByLabel('Display name', { exact: true })
  await expect(editModelId).toHaveValue('gpt-5.4')
  await expect(page.getByRole('main')).toContainText('Cost · 30 days: $7.25')
  await page.reload()
  await navigation.getByRole('link', { name: 'Project workspace' }).click()
  await expect(page).toHaveURL('/projects/team')
  await page.goBack()
  await expect(editModelId).toHaveValue('gpt-5.4')
  await expect(editDisplayName).toHaveValue('Team GPT')
  await editModelId.fill('custom/edit-model')
  await editModelId.press('Enter')
  await expect(editModelId).toHaveValue('custom/edit-model')
  await expect(editDisplayName).toHaveValue('Team GPT')
  const editRouteBreadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  await expect(editRouteBreadcrumb.getByRole('link', { name: 'Models' })).toHaveAttribute('href', '/admin/models')
  await expect(editRouteBreadcrumb.getByText('Edit', { exact: true })).toHaveAttribute('aria-current', 'page')
  await expect(page.getByText('Require API key', { exact: true })).toHaveCount(0)
  await expect(page.getByText('Save request and response content', { exact: true })).toHaveCount(0)

  const scrollPane = page.locator('.shell-scrollbar')
  const footer = page.locator('[data-slot="model-editor-footer"]')
  const initialFooter = await footer.boundingBox()
  await scrollPane.evaluate((element) => element.scrollTo({ top: element.scrollHeight }))
  await expect.poll(async () => scrollPane.evaluate((element) => element.scrollTop)).toBeGreaterThan(0)
  const scrolledFooter = await footer.boundingBox()
  expect(Math.abs((scrolledFooter?.y ?? 0) - (initialFooter?.y ?? 0))).toBeLessThanOrEqual(1)
  const footerCoverage = await footer.evaluate((element) => {
    const footerBox = element.getBoundingClientRect()
    const scrollBox = element.closest('.shell-scrollbar')?.getBoundingClientRect()
    const extension = Number.parseFloat(getComputedStyle(element, '::after').height) || 0
    return { coveredBottom: footerBox.bottom + extension, scrollBottom: scrollBox?.bottom ?? 0 }
  })
  expect(Math.abs(footerCoverage.coveredBottom - footerCoverage.scrollBottom)).toBeLessThanOrEqual(1)
  const saveButtonBottom = await footer.evaluate((element) => {
    const buttons = element.querySelectorAll<HTMLElement>('[data-slot="button"]')
    return buttons.item(buttons.length - 1).getBoundingClientRect().bottom
  })
  expect(footerCoverage.scrollBottom - saveButtonBottom).toBeLessThanOrEqual(20)

  await page.setViewportSize({ width: 1089, height: 1600 })
  await scrollPane.evaluate((element) => element.scrollTo({ top: 0 }))
  const shortContentCoverage = await footer.evaluate((element) => {
    const footerBox = element.getBoundingClientRect()
    const scrollBox = element.closest('.shell-scrollbar')?.getBoundingClientRect()
    const extension = Number.parseFloat(getComputedStyle(element, '::after').height) || 0
    return {
      coveredBottom: footerBox.bottom + extension,
      scrollBottom: scrollBox?.bottom ?? 0,
      scrollHeight: element.closest('.shell-scrollbar')?.scrollHeight ?? 0,
      clientHeight: element.closest('.shell-scrollbar')?.clientHeight ?? 0,
    }
  })
  expect(shortContentCoverage.scrollHeight).toBe(shortContentCoverage.clientHeight)
  expect(Math.abs(shortContentCoverage.coveredBottom - shortContentCoverage.scrollBottom)).toBeLessThanOrEqual(1)
})

test('Model Route editor derives thinking levels and identifies blocking destinations', async ({ page }) => {
  await page.setViewportSize({ width: 820, height: 900 })
  let updateBody: Record<string, unknown> | undefined
  const model = {
    id: 'thinking-route',
    model_id: 'thinking-route',
    display_name: null,
    balance: 'priority',
    target_provider: 'provider',
    target_model: 'wide-model',
    is_enabled: true,
    purpose: 'inference',
    web_search_bound: false,
    created_at: '2026-08-17T00:00:00Z',
    supported_thinking_levels: ['off', 'low', 'high', 'xhigh'],
    targets: [
      {
        id: 'target-wide',
        model_id: 'thinking-route',
        provider_id: 'provider',
        model: 'wide-model',
        route_purposes: ['inference'],
        enabled: true,
        priority: 1,
        first_token_timeout_ms: 60_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        created_at: '2026-08-17T00:00:00Z',
        thinking_level_map: thinkingMap(new Set(['off', 'low', 'high'])),
      },
      {
        id: 'target-narrow',
        model_id: 'thinking-route',
        provider_id: 'provider',
        model: 'narrow-model',
        route_purposes: ['inference'],
        enabled: true,
        priority: 2,
        first_token_timeout_ms: 60_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        created_at: '2026-08-17T00:00:00Z',
        thinking_level_map: thinkingMap(new Set(['low', 'high', 'xhigh'])),
      },
      {
        id: 'target-retired',
        model_id: 'thinking-route',
        provider_id: 'provider',
        model: 'retired-model',
        route_purposes: ['inference'],
        enabled: false,
        priority: 3,
        first_token_timeout_ms: 60_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        created_at: '2026-08-17T00:00:00Z',
        thinking_level_map: thinkingMap(new Set(['off', 'low', 'high', 'max'])),
      },
    ],
  }
  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          {
            id: 'provider',
            name: 'Provider',
            vendor: 'openai-compatible',
            channel: 'default',
            protocol: 'openai-compatible',
            base_url: 'https://provider.example/v1',
            use_proxy: false,
            is_enabled: true,
            model_inventory: {
              total: 3,
              available: 3,
              route_purposes: ['inference'],
              in_progress: false,
              last_check: null,
            },
            created_at: '2026-08-17T00:00:00Z',
            updated_at: '2026-08-17T00:00:00Z',
          },
        ]),
      },
    })
  })
  await page.route('**/api/v1/models', async (route) => {
    await route.fulfill({ json: { data: routePage([model]) } })
  })
  await page.route('**/api/v1/models/thinking-route', async (route) => {
    if (route.request().method() === 'GET') {
      await route.fulfill({ json: { data: model } })
      return
    }
    updateBody = route.request().postDataJSON() as Record<string, unknown>
    await route.fulfill({
      json: {
        data: {
          id: 'thinking-route',
          model_id: 'thinking-route',
          display_name: null,
          balance: 'priority',
          purpose: 'inference',
          web_search_bound: false,
          target_provider: 'provider',
          target_model: 'wide-model',
          is_enabled: updateBody.is_enabled,
          created_at: '2026-08-17T00:00:00Z',
          supported_thinking_levels: ['off', 'low', 'high', 'xhigh'],
          targets: [],
        },
      },
    })
  })

  await page.goto('/models')
  await page.getByRole('main').getByRole('link').filter({ hasText: 'thinking-route' }).click()
  await expect(page.getByRole('button', { name: 'Advanced', exact: true })).toHaveCount(0)
  const enabledSwitch = page.getByRole('switch', { name: 'Enabled', exact: true })
  await expect(enabledSwitch).toBeChecked()
  const enabledControl = page.locator('[data-slot="model-enabled-control"]')
  const [switchBox, controlBox] = await Promise.all([enabledSwitch.boundingBox(), enabledControl.boundingBox()])
  expect((switchBox?.x ?? 0) + (switchBox?.width ?? 0) <= (controlBox?.x ?? 0) + (controlBox?.width ?? 0)).toBe(true)
  await expect
    .poll(() => page.locator('.shell-scrollbar').evaluate((element) => element.scrollWidth - element.clientWidth))
    .toBe(0)
  await enabledSwitch.click()
  await expect(enabledSwitch).not.toBeChecked()

  await page.setViewportSize({ width: 1568, height: 900 })
  const rem = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize))
  await expect
    .poll(async () => {
      const [name, display] = await Promise.all([
        page.locator('#route-model-id').boundingBox(),
        page.locator('#route-display-name').boundingBox(),
      ])
      return Math.abs(display!.y - name!.y) <= 1 && display!.x > name!.x
    })
    .toBe(true)
  const [nameInputBox, displayInputBox, purposeTriggerBox, balanceTriggerBox, columnBox] = await Promise.all([
    page.locator('#route-model-id').boundingBox(),
    page.locator('#route-display-name').boundingBox(),
    page.locator('#route-purpose').boundingBox(),
    page.locator('#route-balance').boundingBox(),
    page.getByRole('region', { name: 'Client model', exact: true }).boundingBox(),
  ])
  for (const box of [nameInputBox, displayInputBox, purposeTriggerBox, balanceTriggerBox, columnBox]) {
    expect(box).not.toBeNull()
  }
  // 契约和计费共用居中的表单宽度；契约列足够宽时字段两两并排，短选项仍保持语义宽度。
  const billing = (await page.getByRole('region', { name: 'Billing', exact: true }).boundingBox())!
  const route = (await page.locator('.route-page').boundingBox())!
  expect(columnBox!.width).toBeGreaterThan(billing.width)
  expect(columnBox!.width).toBeLessThanOrEqual(48 * rem + 1)
  expect(billing.x).toBeGreaterThan(columnBox!.x + columnBox!.width)
  expect(Math.abs(billing.y - columnBox!.y)).toBeLessThanOrEqual(1)
  expect(Math.abs(columnBox!.x - route.x - (route.x + route.width - billing.x - billing.width))).toBeLessThanOrEqual(1)
  const columnRight = columnBox!.x + columnBox!.width
  const cellWidth = (columnBox!.width - 1.5 * rem) / 2
  const rightCellX = columnBox!.x + cellWidth + 1.5 * rem
  // Model ID 的输入框不含右侧清除按钮，因此只校验左缘与不越过左单元格。
  expect(Math.abs(nameInputBox!.x - columnBox!.x)).toBeLessThanOrEqual(1)
  expect(nameInputBox!.x + nameInputBox!.width).toBeLessThanOrEqual(columnBox!.x + cellWidth + 1)
  expect(Math.abs(displayInputBox!.x - rightCellX)).toBeLessThanOrEqual(1)
  expect(Math.abs(displayInputBox!.width - cellWidth)).toBeLessThanOrEqual(1)
  expect(displayInputBox!.x + displayInputBox!.width).toBeLessThanOrEqual(columnRight + 1)
  expect(Math.abs(displayInputBox!.y - nameInputBox!.y)).toBeLessThanOrEqual(1)
  expect(Math.abs(purposeTriggerBox!.x - columnBox!.x)).toBeLessThanOrEqual(1)
  expect(Math.abs(balanceTriggerBox!.x - rightCellX)).toBeLessThanOrEqual(1)
  expect(Math.abs(balanceTriggerBox!.y - purposeTriggerBox!.y)).toBeLessThanOrEqual(1)
  expect(Math.abs(purposeTriggerBox!.width - 16 * rem)).toBeLessThanOrEqual(2)
  expect(balanceTriggerBox!.x + balanceTriggerBox!.width).toBeLessThanOrEqual(columnRight + 1)

  // 设置列不足 42rem 时回到单列，字段自上而下堆叠。
  await page.setViewportSize({ width: 600, height: 900 })
  await expect
    .poll(async () => {
      const [name, display] = await Promise.all([
        page.locator('#route-model-id').boundingBox(),
        page.locator('#route-display-name').boundingBox(),
      ])
      return display!.y > name!.y + name!.height - 1 && Math.abs(display!.x - name!.x) <= 1
    })
    .toBe(true)
  await page.setViewportSize({ width: 1568, height: 900 })

  const thinkingMaps = page.locator('[data-slot="thinking-map"]')
  for (const index of [1, 2]) {
    await page.getByRole('button', { name: `Edit destination ${index}` }).click()
    await expect(thinkingMaps).toHaveCount(1)
    await expect(page.locator('[data-slot="thinking-map-row"]')).toHaveCount(7)
    await expect(page.getByText('Generated', { exact: true })).toHaveCount(0)
    if (index === 1) {
      const effort = thinkingMaps.getByRole('textbox', { name: 'Upstream level for off' })
      await expect(effort).toHaveValue('none')
      await effort.fill(' ')
      await expect(effort).toHaveAttribute('aria-invalid', 'true')
      await page.getByRole('button', { name: 'Confirm' }).click()
      await expect(effort).toBeVisible()
      await effort.fill('vendor-custom')
      await expect(effort).not.toHaveAttribute('aria-invalid', 'true')
      await page.getByRole('dialog').getByRole('button', { name: 'Cancel', exact: true }).click()
      await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
    } else {
      await page.getByRole('button', { name: 'Confirm' }).click()
    }
  }

  const levelCards = page.locator('[data-slot="route-thinking-level"]')
  await expect(levelCards).toHaveCount(7)
  await expect(levelCards).toHaveText(thinkingLevels)
  // Union across enabled destinations: 'off' comes only from wide-model, 'xhigh' only from narrow-model.
  await expect(page.locator('[data-slot="route-thinking-level"][data-level="off"]')).toHaveAttribute(
    'data-supported',
    'true',
  )
  await expect(page.locator('[data-slot="route-thinking-level"][data-level="low"]')).toHaveAttribute(
    'data-supported',
    'true',
  )
  await expect(page.locator('[data-slot="route-thinking-level"][data-level="high"]')).toHaveAttribute(
    'data-supported',
    'true',
  )
  await expect(page.locator('[data-slot="route-thinking-level"][data-level="xhigh"]')).toHaveAttribute(
    'data-supported',
    'true',
  )
  await expect(page.locator('[data-slot="route-thinking-level"][data-level="minimal"]')).toHaveAttribute(
    'data-supported',
    'false',
  )
  const maxLevel = page.locator('[data-slot="route-thinking-level"][data-level="max"]')
  await expect(maxLevel).toHaveAttribute('data-supported', 'false')
  await maxLevel.hover()
  const blockedTooltip = page.locator('[data-slot="tooltip-content"]')
  await expect(blockedTooltip).toContainText('No enabled destination can send this level:')
  await expect(blockedTooltip).toContainText('Destination 1 · Provider · wide-model')
  await expect(blockedTooltip).toContainText('Destination 2 · Provider · narrow-model')
  // The disabled destination supports 'max' but does not count toward the union or the list.
  await expect(blockedTooltip).not.toContainText('retired-model')
  await expect(page.locator('[id^="thinking-level-"]')).toHaveCount(0)
  await page.getByRole('button', { name: 'Save model' }).click()
  await expect.poll(() => updateBody?.is_enabled).toBe(false)
})

test('Route Builder loads Provider Models and edits priority-lane destinations in dialogs', async ({ page }) => {
  const providers = [
    {
      id: 'provider-a',
      name: 'Provider A',
      vendor: 'openai-compatible',
      channel: 'default',
      protocol: 'openai-compatible',
      base_url: 'https://a.example/v1',
      use_proxy: false,
      is_enabled: true,
      model_inventory: {
        total: 4,
        available: 3,
        route_purposes: ['inference', 'image_generation', 'web_search'],
        in_progress: false,
        last_check: null,
      },
      created_at: '2026-08-17T00:00:00Z',
      updated_at: '2026-08-17T00:00:00Z',
    },
    {
      id: 'provider-b',
      name: 'Provider B',
      vendor: 'openai-compatible',
      channel: 'default',
      protocol: 'openai-compatible',
      base_url: 'https://b.example/v1',
      use_proxy: false,
      is_enabled: true,
      model_inventory: {
        total: 4,
        available: 3,
        route_purposes: ['inference', 'image_generation', 'web_search'],
        in_progress: false,
        last_check: null,
      },
      created_at: '2026-08-17T00:00:00Z',
      updated_at: '2026-08-17T00:00:00Z',
    },
  ]
  const available = {
    id: 'gpt-available',
    name: 'GPT Available',
    available: true,
    source_kind: 'discovered',
    snapshot_state: { type: 'imported', source: { type: 'discovery' }, pinned: [] },
    selection_policy: 'auto',
    route_purposes: ['inference'],
    specification: {
      limit: { context: 1050000 },
      modalities: { input: ['image', 'pdf'], output: ['text'] },
      reasoning_efforts: ['low', 'high'],
    },
    revision: 1,
  }
  const unavailable = {
    ...available,
    id: 'gpt-unavailable',
    name: 'GPT Unavailable',
    available: false,
    route_purposes: [],
  }
  const imageModel = { ...available, id: 'image-model', name: 'Image Model', route_purposes: ['image_generation'] }
  const searchModel = { ...available, id: 'search-model', name: 'Search only', route_purposes: ['web_search'] }
  let createAttempts = 0
  let createBody: Record<string, unknown> | undefined

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/providers') {
      await route.fulfill({ json: { data: routePage(providers) } })
      return
    }
    if (path === '/providers/provider-image/models') {
      await route.fulfill({ json: { data: { ...routePage([imageModel]) } } })
      return
    }
    if (path.endsWith('/models')) {
      await route.fulfill({ json: { data: { ...routePage([available, unavailable, imageModel, searchModel]) } } })
      return
    }
    if (path === '/providers/provider-a/model' && request.method() === 'GET') {
      const selected = new URL(request.url()).searchParams.get('model_id') === searchModel.id ? searchModel : available
      await route.fulfill({
        json: {
          data: {
            ...selected,
            metadata: {
              id: selected.id,
              name: selected.name,
              limit: available.specification.limit,
              modalities: available.specification.modalities,
              reasoning_efforts: available.specification.reasoning_efforts,
              cost: { input: 0.25, output: 1, tiers: [] },
            },
            extensions: {},
            created_at: '2026-08-17T00:00:00Z',
            updated_at: '2026-08-17T00:00:00Z',
          },
        },
      })
      return
    }
    if (path.endsWith('/model-capabilities')) {
      await route.fulfill({
        json: {
          data: {
            provider: 'Provider A',
            model_id: available.id,
            context_window: 128000,
            input_modalities: ['text', 'image'],
            output_modalities: ['text'],
          },
        },
      })
      return
    }
    await route.fallback()
  })
  await page.route('**/api/v1/models', async (route) => {
    if (route.request().method() === 'POST') {
      createAttempts += 1
      createBody = route.request().postDataJSON() as Record<string, unknown>
      if (createAttempts === 1) {
        await route.fulfill({ status: 400, json: { error: 'Route validation failed' } })
      } else {
        await route.fulfill({ json: { data: { id: 'route-created', model_id: 'route-created' } } })
      }
      return
    }
    await route.fulfill({ json: { data: routePage([]) } })
  })

  await page.goto('/models/new')
  await page.getByRole('link', { name: 'Cancel' }).click()
  await expect(page).toHaveURL(/\/models$/)
  await expect(page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })).toHaveCount(0)

  await page.goto('/models/new')
  const modelSearch = page.getByRole('combobox', { name: 'Model ID', exact: true })
  const displayName = page.getByLabel('Display name', { exact: true })
  await modelSearch.fill('draft-model')
  const beforeUnloadDialog = page.waitForEvent('dialog')
  const reloadAttempt = page.evaluate(() => window.location.reload())
  const browserLeaveWarning = await beforeUnloadDialog
  expect(browserLeaveWarning.type()).toBe('beforeunload')
  await browserLeaveWarning.dismiss()
  await reloadAttempt
  await expect(modelSearch).toHaveValue('draft-model')

  await page.getByRole('link', { name: 'Cancel' }).click()
  const discardDialog = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  await expect(discardDialog).toBeVisible()
  await discardDialog.getByRole('button', { name: 'Keep editing' }).click()
  await expect(page).toHaveURL(/\/models\/new$/)
  await expect(modelSearch).toHaveValue('draft-model')
  await page.getByRole('link', { name: 'Cancel' }).click()
  await discardDialog.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/\/models$/)

  await page.goto('/models/new')
  await expect(page.getByRole('heading', { name: 'Add model' })).toBeVisible()
  await expect(page.getByRole('combobox', { name: 'Purpose', exact: true })).toHaveText('Inference')
  const createRouteBreadcrumb = page.getByRole('navigation', { name: 'Breadcrumb' })
  await expect(createRouteBreadcrumb.getByRole('link', { name: 'Models' })).toHaveAttribute('href', '/admin/models')
  await expect(createRouteBreadcrumb.getByText('Create', { exact: true })).toHaveAttribute('aria-current', 'page')
  await expect(modelSearch).toHaveAttribute('placeholder', 'Search or enter Model ID')
  await expect(displayName).toHaveAttribute('placeholder', 'e.g. GPT-5.4')
  await modelSearch.fill('GPT-5.4')
  await expect(page.getByRole('option', { name: /GPT-5\.4.*openai\/gpt-5\.4/ })).toBeVisible()
  await page.getByRole('option', { name: /GPT-5\.4.*openai\/gpt-5\.4/ }).click()
  await expect(modelSearch).toHaveValue('gpt-5.4')
  await expect(displayName).toHaveValue('GPT-5.4')
  await modelSearch.fill('Claude Opus')
  await page.getByRole('option', { name: /Claude Opus 4\.6.*anthropic\/claude-opus-4\.6/ }).click()
  await expect(modelSearch).toHaveValue('claude-opus-4.6')
  await expect(displayName).toHaveValue('Claude Opus 4.6')
  await displayName.fill('Team GPT')
  await modelSearch.fill('custom/model')
  await modelSearch.press('Enter')
  await expect(modelSearch).toHaveValue('custom/model')
  await expect(displayName).toHaveValue('Team GPT')
  expect(createAttempts).toBe(0)
  await page.getByRole('button', { name: 'Clear selected model' }).click()
  await expect(modelSearch).toHaveValue('')
  await expect(displayName).toHaveValue('')
  await modelSearch.fill('openai/gpt-5.4')
  await page.getByRole('option', { name: /GPT-5\.4.*openai\/gpt-5\.4/ }).click()
  await displayName.fill('')
  await page.getByRole('button', { name: 'Add destination' }).click()
  await page.getByRole('combobox', { name: 'Destination 1 provider', exact: true }).click()
  await page.getByRole('option', { name: 'Provider A' }).click()
  await expect(page.getByRole('combobox', { name: 'Destination 1 model', exact: true })).toHaveValue('')
  await expect(page.getByRole('combobox', { name: 'Destination 1 model', exact: true })).toBeEnabled()
  await page.getByRole('combobox', { name: 'Destination 1 model', exact: true }).click()
  await expect(page.getByRole('option', { name: /GPT Available.*gpt-available/ })).toBeVisible()
  await expect(page.getByRole('option', { name: /GPT Unavailable/ })).toHaveCount(0)
  await expect(page.getByRole('option', { name: /Image Model/ })).toHaveCount(0)
  await expect(page.getByRole('option', { name: /Search only/ })).toHaveCount(0)
  await page.getByRole('option', { name: /GPT Available.*gpt-available/ }).click()
  await expect(page.getByRole('button', { name: 'Confirm', exact: true })).toBeEnabled()
  const dialogSpecification = page.getByRole('dialog').getByRole('group', { name: 'Model specification' })
  await expect(dialogSpecification).toContainText('1.05M')
  await expect(dialogSpecification).toContainText('Input')
  await expect(dialogSpecification).toContainText('Output')
  await expect(dialogSpecification).toContainText('Image')
  await expect(dialogSpecification).toContainText('PDF')
  await expect(dialogSpecification).toContainText('Text')
  await page.getByRole('button', { name: 'View model details' }).click()
  const detailDialog = page.getByRole('dialog').filter({ has: page.getByRole('heading', { name: 'GPT Available' }) })
  const detailSpecification = detailDialog.getByRole('region', { name: 'Model specification' })
  await expect(detailSpecification).toContainText('1,050,000 tokens')
  const detailModalities = detailSpecification.locator('dd').filter({ has: page.getByRole('list') })
  await expect(detailModalities.nth(0).getByRole('listitem')).toHaveText(['Image', 'PDF'])
  await expect(detailModalities.nth(1).getByRole('listitem')).toHaveText(['Text'])
  await expect(detailSpecification).toContainText('high')
  await expect(detailDialog).toContainText('$0.25')
  await expect(detailDialog.getByText('$1', { exact: true })).toBeVisible()
  await detailDialog.getByRole('button', { name: 'Close' }).click()
  await page.getByRole('button', { name: 'Confirm' }).click()
  const savedDestination = page.getByRole('button', { name: 'Edit destination 1' })
  await expect(savedDestination).toContainText('GPT Available')
  await expect(savedDestination).toContainText('Provider A')
  await expect(savedDestination).not.toContainText('gpt-available')
  await expect(savedDestination).not.toContainText('Context')

  await savedDestination.click({ position: { x: 4, y: 4 } })
  await expect(page.getByRole('dialog')).toBeVisible()
  await page.getByRole('button', { name: 'Confirm' }).click()

  await page.getByRole('button', { name: 'Add destination' }).click()
  await page.getByRole('combobox', { name: 'Destination 2 provider', exact: true }).fill('Provider A')
  await expect(page.getByRole('option', { name: 'Provider B' })).toHaveCount(0)
  await page.getByRole('option', { name: 'Provider A' }).click()
  await page.getByRole('combobox', { name: 'Destination 2 model', exact: true }).click()
  await page.getByRole('option', { name: /GPT Available.*gpt-available/ }).click()
  await page.getByRole('button', { name: 'Confirm' }).click()
  await expect(page.getByRole('button', { name: 'Edit destination 2' })).toContainText('GPT Available')

  await expect(page.getByRole('group', { name: 'Insert as the highest priority' })).toBeVisible()
  await page
    .getByRole('button', { name: 'Edit destination 1' })
    .dragTo(page.locator('[data-slot="target-priority-connector"][data-position="empty"]'))
  await expect(page.getByLabel('Layer 1')).toBeVisible()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(page.getByLabel('Destination 1 priority')).toHaveCount(0)
  const savedGroup = page
    .locator('[data-slot="target-lane"]')
    .first()
    .locator('[data-slot="target-model-group"]')
    .first()
  await expect(savedGroup).toContainText('Context 1.05M')
  await expect(savedGroup).toContainText('Image')
  await expect(savedGroup).toContainText('PDF')
  await expect(savedGroup).toContainText('Text')
  await expect(savedGroup).not.toContainText('Max output')

  await savedDestination.click({ position: { x: 4, y: 4 } })
  await expect(page.getByRole('dialog')).toBeVisible()
  await page.getByRole('button', { name: 'Confirm' }).click()
  await savedDestination.focus()
  await page.keyboard.press('Space')
  await expect(page.getByRole('dialog')).toBeVisible()
  await page.getByRole('button', { name: 'Confirm' }).click()

  await page.locator('#route-balance').getByRole('radio', { name: 'Latency preference', exact: true }).click()
  await expect(page.getByLabel('Destination 1 traffic share')).toHaveCount(0)
  await expect(page.getByLabel('Layer 1')).toBeVisible()

  await page.getByRole('button', { name: 'Edit destination 1' }).click()
  await page.getByRole('combobox', { name: 'Destination 1 provider', exact: true }).click()
  await page.getByRole('option', { name: 'Provider B' }).click()
  await expect(page.getByRole('combobox', { name: 'Destination 1 model', exact: true })).toHaveValue('')
  await expect(page.getByRole('button', { name: 'Confirm', exact: true })).toBeDisabled()
  await expect(page.getByRole('dialog').getByRole('group', { name: 'Model specification' })).toHaveCount(0)
  await page.getByRole('combobox', { name: 'Destination 1 model', exact: true }).click()
  await page.getByRole('option', { name: /GPT Available.*gpt-available/ }).click()
  await page.getByRole('button', { name: 'Confirm' }).click()

  await page.getByRole('switch', { name: 'Enabled' }).click()
  await page.getByRole('button', { name: 'Save model' }).click()
  await expect.poll(() => createAttempts).toBe(1)
  const validationError = page.locator('[data-sonner-toast]')
  await expect(validationError).toBeVisible()
  await expect(modelSearch).toHaveValue('gpt-5.4')
  await page.getByRole('button', { name: 'Edit destination 1' }).click()
  await expect(page.getByRole('combobox', { name: 'Destination 1 model', exact: true })).toHaveValue('GPT Available')
  await page.getByRole('button', { name: 'Confirm' }).click()
  await expect(page.getByRole('switch', { name: 'Enabled' })).not.toBeChecked()
  // 指针停在 toast 上会暂停它的计时；节奏调整后确认按钮落在 toast 下方，先移开。
  await page.mouse.move(0, 0)
  await expect(validationError).toBeHidden({ timeout: 10_000 })
  await page.getByRole('button', { name: 'Save model' }).click()
  await expect.poll(() => createAttempts).toBe(2)
  expect(createBody?.model_id).toBe('gpt-5.4')
  expect(createBody?.purpose).toBe('inference')
  expect(createBody?.display_name).toBeNull()
  expect(createBody?.targets).toEqual([
    expect.objectContaining({ provider_id: 'provider-b', model: 'gpt-available' }),
    expect.objectContaining({ provider_id: 'provider-a', model: 'gpt-available' }),
  ])
  expect(createBody?.is_enabled).toBe(false)
  await expect(page).toHaveURL(/\/models$/)
  await expect(page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })).toHaveCount(0)

  await page.goto('/models/new')
  await modelSearch.fill('research-search')
  await modelSearch.press('Enter')
  await page.getByRole('combobox', { name: 'Purpose', exact: true }).click()
  await page.getByRole('option', { name: 'Web Search', exact: true }).click()
  await page.getByRole('button', { name: 'Add destination' }).click()
  await page.getByRole('combobox', { name: 'Destination 1 provider', exact: true }).click()
  await page.getByRole('option', { name: 'Provider A' }).click()
  await page.getByRole('combobox', { name: 'Destination 1 model', exact: true }).click()
  await expect(page.getByRole('option', { name: /GPT Available|Image Model/ })).toHaveCount(0)
  await page.getByRole('option', { name: /Search only/ }).click()
  await page.getByRole('button', { name: 'Confirm', exact: true }).click()
  await page
    .getByRole('button', { name: 'Edit destination 1' })
    .dragTo(page.locator('[data-slot="target-priority-connector"][data-position="empty"]'))
  await expect(page.getByLabel('Layer 1')).toContainText('Search only')
  await page.getByRole('button', { name: 'Save model' }).click()
  await expect(page).toHaveURL(/\/models$/)
  expect(createBody).toMatchObject({
    model_id: 'research-search',
    purpose: 'web_search',
    targets: [expect.objectContaining({ provider_id: 'provider-a', model: 'search-model', enabled: true })],
  })
})

test('Model ID remains editable while the Canonical Model catalog fails to load', async ({ page }) => {
  let releaseCatalog!: () => void
  const catalogGate = new Promise<void>((resolve) => {
    releaseCatalog = resolve
  })
  let createAttempts = 0

  await page.route('**/api/v1/catalog/models', async (route) => {
    await catalogGate
    await route.fulfill({ status: 503, json: { error: 'Catalog unavailable' } })
  })
  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({ json: { data: routePage([]) } })
  })
  await page.route('**/api/v1/models', async (route) => {
    if (route.request().method() === 'POST') createAttempts += 1
    await route.fulfill({ json: { data: routePage([]) } })
  })

  await page.goto('/models/new')
  const modelId = page.getByRole('combobox', { name: 'Model ID', exact: true })
  await expect(modelId).toBeEnabled()
  await modelId.fill('custom/offline-model')
  await modelId.press('Enter')
  await expect(modelId).toHaveValue('custom/offline-model')
  expect(createAttempts).toBe(0)

  releaseCatalog()
  await expect(modelId).toBeEnabled()
  await modelId.fill('custom/after-failure')
  await expect(modelId).toHaveValue('custom/after-failure')
})

test('Destination status reflects runtime state without overwriting the editor draft', async ({ page }) => {
  const model = {
    id: 'status-route',
    model_id: 'status-route',
    display_name: null,
    balance: 'traffic_equalization',
    target_provider: 'provider',
    target_model: 'upstream-model',
    is_enabled: true,
    purpose: 'inference',
    web_search_bound: false,
    created_at: '2026-08-17T00:00:00Z',
    supported_thinking_levels: [],
    targets: [
      {
        id: 'target-one',
        model_id: 'status-route',
        backend_kind: 'provider',
        provider_id: 'provider',
        model: 'upstream-model',
        route_purposes: ['inference'],
        enabled: true,
        priority: 1,
        first_token_timeout_ms: 60_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        created_at: '2026-08-17T00:00:00Z',
        thinking_level_map: [],
      },
    ],
  }
  let statusMode: 'cooling' | 'available' | 'error' | 'paused' | 'invalid' = 'cooling'
  let writes = 0

  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          {
            id: 'provider',
            name: 'Provider',
            vendor: 'openai-compatible',
            channel: 'default',
            protocol: 'openai-compatible',
            base_url: 'https://provider.example/v1',
            use_proxy: false,
            is_enabled: true,
            model_inventory: {
              total: 3,
              available: 3,
              route_purposes: ['inference'],
              in_progress: false,
              last_check: null,
            },
            created_at: '2026-08-17T00:00:00Z',
            updated_at: '2026-08-17T00:00:00Z',
          },
        ]),
      },
    })
  })
  await page.route('**/api/v1/models/status-route', async (route) => {
    if (route.request().method() !== 'GET') writes++
    await route.fulfill({ json: { data: model } })
  })
  await page.route('**/api/v1/models/status-route/target-statuses', async (route) => {
    if (statusMode === 'error') {
      await route.fulfill({ status: 503, json: { error: 'Status store unavailable' } })
      return
    }
    await route.fulfill({
      json: {
        data: routePage([
          {
            target_id: 'target-one',
            backend_kind: 'provider',
            provider_id: 'provider',
            model: 'upstream-model',
            state: statusMode === 'available' ? 'available' : 'cooling_down',
            allowance_suspended: statusMode === 'paused' || statusMode === 'invalid',
            credential_invalid: statusMode === 'invalid',
            cooldown_remaining_ms: statusMode === 'cooling' ? 42_000 : null,
          },
        ]),
      },
    })
  })

  await page.goto('/models/status-route')

  const resourceTitle = page.getByRole('heading', { level: 1 })
  await expect(resourceTitle).toHaveText('status-route')
  const card = page.locator('[data-slot="target-card"][data-key="target-1"]')
  const mark = card.locator('button[data-tone]')
  await expect(mark).toHaveAccessibleName('Cooling down · 42s left')
  await mark.focus()
  await expect(page.getByRole('tooltip')).toHaveText('Cooling down · 42s left')
  await page.keyboard.press('Escape')
  await expect(page.getByRole('tooltip')).toHaveCount(0)

  await page.locator('#route-display-name').fill('My unsaved label')
  await expect(resourceTitle).toHaveText('status-route')
  statusMode = 'paused'
  await expect(mark).toHaveAccessibleName('Allowance paused')
  await mark.hover()
  await expect(page.getByRole('tooltip')).toHaveText('Allowance paused')
  statusMode = 'invalid'
  await expect(mark).toHaveAccessibleName('Invalid')
  statusMode = 'available'
  await expect(mark).toHaveAccessibleName('Available')
  await expect(page.locator('#route-display-name')).toHaveValue('My unsaved label')

  const purposeSelect = page.getByRole('combobox', { name: 'Purpose', exact: true })
  await purposeSelect.click()
  await page.getByRole('option', { name: 'Image Generation', exact: true }).click()
  await expect(mark).toHaveAccessibleName('Destination does not support this purpose')
  await expect(mark).toHaveAttribute('data-tone', 'error')
  await expect(page.getByRole('alert')).toHaveCount(0)
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect(page.getByRole('alert')).toContainText('Provider · upstream-model')
  expect(writes).toBe(0)
  await purposeSelect.click()
  await page.getByRole('option', { name: 'Inference', exact: true }).click()
  await expect(mark).toHaveAccessibleName('Available')

  statusMode = 'error'
  await expect(mark).toHaveCount(0)
  const failure = page.getByRole('status').filter({ hasText: 'Destination status unavailable' })
  await expect(failure).toContainText('Request failed')
  const retryButton = page.getByRole('button', { name: 'Retry' })
  await expect(retryButton).toBeEnabled()

  statusMode = 'available'
  await retryButton.click()
  await expect(mark).toHaveAccessibleName('Available')
  await expect(page.getByRole('status').filter({ hasText: 'Destination status unavailable' })).toHaveCount(0)
  await expect(page.locator('#route-display-name')).toHaveValue('My unsaved label')
})

const geometryProvider = (
  id: string,
  name: string,
  routePurposes: ('inference' | 'image_generation' | 'web_search')[] = ['inference'],
  overrides: Record<string, unknown> = {},
) => ({
  id,
  name,
  vendor: 'openai-compatible',
  channel: 'default',
  protocol: 'openai-compatible',
  base_url: `https://${id}.example/v1`,
  use_proxy: false,
  is_enabled: true,
  model_inventory: {
    total: routePurposes.length,
    available: routePurposes.length,
    route_purposes: routePurposes,
    in_progress: false,
    last_check: null,
  },
  created_at: '2026-08-17T00:00:00Z',
  updated_at: '2026-08-17T00:00:00Z',
  ...overrides,
})

test('Destination provider dropdown is not clipped by the dialog edge or a short viewport', async ({ page }) => {
  const providers = Array.from({ length: 14 }, (_, index) => geometryProvider(`provider-${index}`, `Provider ${index}`))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))

  // 712：候选列表比矮对话框更高，会越过对话框下缘；420：视口比列表高度上限更矮。
  for (const height of [712, 420]) {
    await page.setViewportSize({ width: 1568, height })
    await page.goto('/models/new')
    await page.getByRole('button', { name: 'Add destination', exact: true }).click()
    await page.getByRole('dialog').getByRole('combobox', { name: 'Destination 1 provider', exact: true }).click()
    const options = page.getByRole('listbox')
    await expect(options).toBeVisible()
    // 列表整体落在视口内，且最底部一行能被命中，说明没有被对话框或视口裁掉。
    await expect
      .poll(() =>
        options.evaluate((list) => {
          const box = list.getBoundingClientRect()
          const hit = document.elementFromPoint(box.left + box.width / 2, box.bottom - 4)
          return { fitsViewport: box.top >= 0 && box.bottom <= window.innerHeight, reachable: list.contains(hit) }
        }),
      )
      .toEqual({ fitsViewport: true, reachable: true })
  }
})

test('Models empty state is global, never names an arbitrary provider, and points at the provider model list', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
  let providerList = [geometryProvider('alpha', 'Alpha service'), geometryProvider('beta', 'Beta service')]
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providerList) } }))
  const main = page.getByRole('main')

  await page.goto('/models')
  await expect(main.getByText('No models configured', { exact: true })).toBeVisible()
  await expect(main).not.toContainText('Alpha service')
  await expect(main).not.toContainText('Beta service')
  await expect(main.getByRole('link', { name: 'Browse provider models', exact: true })).toHaveAttribute(
    'href',
    '/admin/providers',
  )
  await expect(main.getByRole('link', { name: 'Add a model manually', exact: true })).toHaveAttribute(
    'href',
    '/admin/models/new',
  )

  // 只有一个供应商时直接进入它的模型清单。
  providerList = [geometryProvider('alpha', 'Alpha service')]
  await page.reload()
  await expect(main.getByRole('link', { name: 'Browse provider models', exact: true })).toHaveAttribute(
    'href',
    '/admin/providers/alpha?view=models',
  )

  // 没有供应商时仍先引导连接供应商。
  providerList = []
  await page.reload()
  await expect(main.getByText('Connect a provider first', { exact: true })).toBeVisible()
  await expect(main.getByRole('link', { name: 'Go to providers', exact: true })).toBeVisible()
  await expect(main.getByRole('link', { name: 'Browse provider models' })).toHaveCount(0)
})

test('New model keeps the first destination layer on screen and offers a compact add action without empty topology', async ({
  page,
}) => {
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({ json: { data: routePage([geometryProvider('geo', 'Geo service')]) } }),
  )
  await page.route('**/api/v1/providers/geo/models', (route) => route.fulfill({ json: { data: { ...routePage([]) } } }))
  await page.route('**/api/v1/providers/geo/model?*', (route) =>
    route.fulfill({ json: { data: { id: 'geo-model', metadata: {}, thinking_level_map: [] } } }),
  )

  // 390：没有任何目标时，首屏可见紧凑的「添加请求目标」，没有空插入区与空停用区。
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/models/new')
  const add = page.getByRole('button', { name: 'Add destination', exact: true })
  await expect(add).toBeVisible()
  await expect(add).toBeInViewport({ ratio: 1 })
  const footerBox = (await page.locator('[data-slot="model-editor-footer"]').boundingBox())!
  const addBox = (await add.boundingBox())!
  expect(addBox.y + addBox.height).toBeLessThanOrEqual(footerBox.y + 0.5)
  await expect(page.locator('[data-slot="target-priority-connector"]')).toHaveCount(0)
  await expect(page.locator('[data-slot="target-dock"]')).toHaveCount(0)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)

  const main = page.getByRole('main')
  const mainBox = (await main.boundingBox())!
  const bottom = mainBox.y + mainBox.height
  expect(Math.abs(footerBox.y + footerBox.height - bottom)).toBeLessThanOrEqual(1)
  await main.evaluate((node) => node.scrollTo({ top: node.scrollHeight }))
  const lastSection = (await page.getByRole('region', { name: 'Thinking levels', exact: true }).boundingBox())!
  const scrolledFooter = (await page.locator('[data-slot="model-editor-footer"]').boundingBox())!
  expect(lastSection.y + lastSection.height).toBeLessThanOrEqual(scrolledFooter.y + 1)
  expect(Math.abs(scrolledFooter.y + scrolledFooter.height - bottom)).toBeLessThanOrEqual(1)

  // 1440：预填一个目标时，首个优先级层完整出现在首屏内。
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/models/new?provider=geo&model=geo-model')
  const lane = page.locator('[data-slot="target-lane"]').first()
  await expect(lane).toBeVisible()
  const laneBox = (await lane.boundingBox())!
  expect(laneBox.y + laneBox.height).toBeLessThanOrEqual(900)
  // 层外没有装饰圈与阴影。
  expect(await lane.evaluate((element) => getComputedStyle(element).boxShadow)).toBe('none')
})

test('Model editor keeps lanes, disabled area and footer on the form column at every width', async ({ page }) => {
  const target = (id: string, priority: number, enabled: boolean) => ({
    id,
    model_id: 'wide-route',
    provider_id: 'geo',
    model: `upstream-${id}`,
    route_purposes: ['inference'],
    enabled,
    priority,
    first_token_timeout_ms: 60_000,
    target_retry_budget: 5,
    target_cooldown_ms: 120_000,
    created_at: '2026-08-17T00:00:00Z',
    thinking_level_map: [],
  })
  const saved = {
    id: 'wide-route',
    model_id: 'wide-route',
    display_name: 'Wide route',
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: [],
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      target('a', 3, true),
      target('b', 3, true),
      target('c', 2, true),
      target('d', 1, true),
      target('e', 1, true),
      target('f', 0, false),
    ],
  }
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({ json: { data: routePage([geometryProvider('geo', 'Geo service')]) } }),
  )
  await page.route('**/api/v1/providers/geo/models', (route) => route.fulfill({ json: { data: { ...routePage([]) } } }))
  await page.route('**/api/v1/models/wide-route', (route) => route.fulfill({ json: { data: saved } }))
  await page.route('**/api/v1/models/wide-route/target-statuses', (route) =>
    route.fulfill({ json: { data: routePage([]) } }),
  )

  const stackBoxes = async () => {
    const form = (await page.locator('form').first().boundingBox())!
    const stack = (await page.locator('[data-slot="target-lane-stack"]').boundingBox())!
    const dock = (await page.locator('[data-slot="target-dock"]').boundingBox())!
    const footer = (await page.locator('[data-slot="model-editor-footer"]').boundingBox())!
    const save = (await page.getByRole('button', { name: 'Save model', exact: true }).boundingBox())!
    const title = (await page.getByRole('heading', { level: 1 }).boundingBox())!
    return { form, stack, dock, footer, save, title }
  }
  const rem = 16
  for (const width of [2560, 1440, 1024, 390]) {
    await page.setViewportSize({ width, height: 1440 })
    await page.goto('/models/wide-route')
    const cards = page.locator('[data-slot="target-lane"] [data-slot="target-card"]')
    await expect(cards).toHaveCount(5)
    const { form, stack, dock, footer, save, title } = await stackBoxes()
    const contract = (await page.getByRole('region', { name: 'Client model', exact: true }).boundingBox())!
    const billing = (await page.getByRole('region', { name: 'Billing', exact: true }).boundingBox())!
    expect(Math.abs(contract.x - form.x)).toBeLessThanOrEqual(1)
    expect(Math.abs(billing.x + billing.width - form.x - form.width)).toBeLessThanOrEqual(1)
    if (width >= 1440) {
      expect(contract.width).toBeGreaterThan(billing.width)
      expect(billing.x).toBeGreaterThan(contract.x + contract.width)
      expect(Math.abs(contract.y - billing.y)).toBeLessThanOrEqual(1)
    } else {
      expect(form.width).toBeLessThanOrEqual(48 * rem + 1)
      expect(billing.y).toBeGreaterThan(contract.y + contract.height)
      expect(Math.abs(contract.x - billing.x)).toBeLessThanOrEqual(1)
    }
    // 页头、层栈、停用区与固定操作区共用表单列的左缘；右缘上，层栈、停用区、固定操作区与主操作按钮对齐。
    expect(Math.abs(title.x - form.x)).toBeLessThanOrEqual(1)
    for (const box of [stack, dock, footer]) {
      expect(Math.abs(box.x - form.x), `left edge at ${width}`).toBeLessThanOrEqual(1)
      expect(Math.abs(box.x + box.width - (form.x + form.width)), `right edge at ${width}`).toBeLessThanOrEqual(1)
    }
    expect(Math.abs(save.x + save.width - (form.x + form.width))).toBeLessThanOrEqual(1)
    // 停用区在层栈之下，高度只随卡片，不被拉伸。
    expect(dock.y).toBeGreaterThanOrEqual(stack.y + stack.height - 1)
    const disabledCard = (await page.locator('[data-slot="target-dock"] [data-slot="target-card"]').boundingBox())!
    expect(dock.height).toBeLessThan(disabledCard.height + 120)
    // 每张卡都落在层栈内，不越过表单列。
    for (const card of await cards.evaluateAll((elements) =>
      elements.map((element) => {
        const { x, width } = element.getBoundingClientRect()
        return { x, right: x + width }
      }),
    )) {
      expect(card.x).toBeGreaterThanOrEqual(form.x - 0.5)
      expect(card.right).toBeLessThanOrEqual(form.x + form.width + 0.5)
    }
    // 表单列在内容容器内居中（窄屏时与容器等宽）。
    const route = (await page.locator('.route-page').boundingBox())!
    expect(Math.abs(form.x - route.x - (route.x + route.width - form.x - form.width))).toBeLessThanOrEqual(1)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
    expect(await page.getByRole('main').evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  }
})

// 三层启用目标（优先级 3/2/1）加一个停用目标；停用区在窄视口中位于首屏之外。
async function mockScrollRoute(page: Page): Promise<void> {
  const target = (id: string, priority: number, enabled: boolean) => ({
    id,
    model_id: 'scroll-route',
    provider_id: 'geo',
    model: `upstream-${id}`,
    route_purposes: ['inference'],
    enabled,
    priority,
    first_token_timeout_ms: 60_000,
    target_retry_budget: 5,
    target_cooldown_ms: 120_000,
    created_at: '2026-08-17T00:00:00Z',
    thinking_level_map: [],
  })
  const saved = {
    id: 'scroll-route',
    model_id: 'scroll-route',
    display_name: 'Scroll route',
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: [],
    created_at: '2026-08-17T00:00:00Z',
    targets: [target('a', 3, true), target('b', 2, true), target('c', 1, true), target('d', 0, false)],
  }
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({ json: { data: routePage([geometryProvider('geo', 'Geo service')]) } }),
  )
  await page.route('**/api/v1/providers/geo/models', (route) => route.fulfill({ json: { data: { ...routePage([]) } } }))
  await page.route('**/api/v1/models/scroll-route', (route) => route.fulfill({ json: { data: saved } }))
  await page.route('**/api/v1/models/scroll-route/target-statuses', (route) =>
    route.fulfill({ json: { data: routePage([]) } }),
  )
}

test('Dragging a destination toward the page edge scrolls the page so it can reach the disabled area', async ({
  page,
}) => {
  await mockScrollRoute(page)

  await page.setViewportSize({ width: 1440, height: 560 })
  await page.goto('/models/scroll-route')
  const main = page.getByRole('main')
  const dock = page.locator('[data-slot="target-dock"]')
  const footer = page.locator('[data-slot="model-editor-footer"]')
  const enabledCards = page.locator('[data-slot="target-lane"] [data-slot="target-card"]')
  await expect(enabledCards).toHaveCount(3)
  // 慢设备上连续移动可能只产生 dragenter；在首屏渲染完成后开启 CPU 降速，仍须及时停止边缘滚动并允许落下。
  const session = await page.context().newCDPSession(page)
  await session.send('Emulation.setCPUThrottlingRate', { rate: 6 })
  await enabledCards.first().scrollIntoViewIfNeeded()
  const initialScroll = await main.evaluate((element) => element.scrollTop)
  // 停用区一开始被页面底部挡在视口外。
  expect((await dock.boundingBox())!.y).toBeGreaterThan(560)

  const source = (await enabledCards.first().boundingBox())!
  await page.mouse.move(source.x + source.width / 2, source.y + source.height / 2)
  await page.mouse.down()
  await page.mouse.move(source.x + source.width / 2, source.y + source.height / 2 + 40, { steps: 5 })

  // 指针停在底部固定操作栏上，页面持续向下滚动。
  const footerBox = (await footer.boundingBox())!
  await page.mouse.move(footerBox.x + footerBox.width / 2, footerBox.y + footerBox.height / 2, { steps: 5 })
  // Playwright 手动拖拽进入新区域后需再移动一次，才能可靠触发 dragover。
  await page.mouse.move(footerBox.x + footerBox.width / 2, footerBox.y + footerBox.height / 2)
  await expect
    .poll(async () => {
      const dockBox = (await dock.boundingBox())!
      const footerTop = (await footer.boundingBox())!.y
      return dockBox.y + dockBox.height <= footerTop
    })
    .toBe(true)
  expect(await main.evaluate((element) => element.scrollTop)).toBeGreaterThan(initialScroll)

  // 指针回到停用区后滚动停止，松手即可停用目标。
  // mouse.move 返回时指针拖拽事件未必已被页面处理；等指针位置更新后再取基线。
  const dragPointer = await page.evaluateHandle(() => {
    const latest = { clientY: Number.NaN }
    const track = (event: MouseEvent) => (latest.clientY = event.clientY)
    document.addEventListener('pointermove', track, { capture: true })
    document.addEventListener('dragenter', track, { capture: true })
    document.addEventListener('dragover', track, { capture: true })
    return latest
  })
  const dockBox = (await dock.boundingBox())!
  const dockCenterY = dockBox.y + dockBox.height / 2
  await page.mouse.move(dockBox.x + dockBox.width / 2, dockCenterY, { steps: 5 })
  await page.mouse.move(dockBox.x + dockBox.width / 2, dockCenterY)
  await page.waitForFunction(({ pointer, y }) => Math.abs(pointer.clientY - y) < 1, {
    pointer: dragPointer,
    y: dockCenterY,
  })
  const stoppedScrolling = await main.evaluate(async (element) => {
    const scrollTop = element.scrollTop
    for (let frame = 0; frame < 3; frame += 1) {
      const { promise, resolve } = Promise.withResolvers<number>()
      requestAnimationFrame(resolve)
      await promise
      if (element.scrollTop !== scrollTop) return false
    }
    return true
  })
  expect(stoppedScrolling).toBe(true)
  await page.mouse.up()
  await expect(enabledCards).toHaveCount(2)
  await expect(dock.locator('[data-slot="target-card"]')).toHaveCount(2)
})

test.describe('touch drag on a phone', () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 740 } })

  test('layer and destination actions keep the same draft when the editor changes width', async ({ page }) => {
    await mockScrollRoute(page)
    await page.goto('/models/scroll-route')
    const lanes = page.locator('[data-slot="target-lane"]')
    const first = lanes.first()
    await first.getByRole('button', { name: 'Move layer down' }).tap()
    await expect(first).toContainText('upstream-b')
    await first.getByRole('button', { name: 'More actions for destination 2' }).tap()
    await page.getByRole('menuitem', { name: 'Move to Layer 2' }).tap()
    await expect(lanes).toHaveCount(2)
    await expect(first).toContainText('upstream-a')
    await expect(first).toContainText('upstream-b')

    await page.setViewportSize({ width: 1280, height: 900 })
    await first.getByRole('button', { name: 'More actions for destination 2' }).click()
    await page.getByRole('menuitem', { name: 'Move destination 2 up' }).click()
    await expect(lanes).toHaveCount(3)
    await expect(first).toContainText('upstream-b')
    await page.setViewportSize({ width: 320, height: 800 })
    await lanes.nth(1).getByRole('button', { name: 'Merge up' }).tap()
    await expect(lanes).toHaveCount(2)
    await expect(first).toContainText('upstream-a')
    await expect(first).toContainText('upstream-b')
  })

  test('a destination moves between layers and into the disabled area by its handle, and a tap still opens the editor', async ({
    page,
  }) => {
    await mockScrollRoute(page)
    await page.goto('/models/scroll-route')
    const main = page.getByRole('main')
    const lanes = page.locator('[data-slot="target-lane"]')
    const dock = page.locator('[data-slot="target-dock"]')
    const footer = page.locator('[data-slot="model-editor-footer"]')
    // 表单键按保存顺序生成：a/b/c 依次是 target-1/2/3。
    const card = (id: 'a' | 'b' | 'c') =>
      page.locator(`[data-slot="target-card"][data-key="target-${'abc'.indexOf(id) + 1}"]`)
    const handle = (id: 'a' | 'b' | 'c') => card(id).locator('[data-slot="target-drag-handle"]')
    await expect(lanes).toHaveCount(3)

    // 浏览器不会为触屏补发 HTML5 拖放，这里直接用 CDP 注入真实触点。
    const cdp = await page.context().newCDPSession(page)
    const touch = (type: 'touchStart' | 'touchMove' | 'touchEnd', point?: { x: number; y: number }) =>
      cdp.send('Input.dispatchTouchEvent', { type, touchPoints: point && type !== 'touchEnd' ? [point] : [] })
    const centerOf = async (locator: ReturnType<Page['locator']>) => {
      const box = (await locator.boundingBox())!
      return { x: box.x + box.width / 2, y: box.y + box.height / 2 }
    }
    const moveTo = async (from: { x: number; y: number }, to: { x: number; y: number }) => {
      for (let step = 1; step <= 8; step++) {
        await touch('touchMove', { x: from.x + ((to.x - from.x) * step) / 8, y: from.y + ((to.y - from.y) * step) / 8 })
      }
    }

    // 不拖动的点按手柄与点按卡片一致：打开目标编辑器。
    await handle('c').scrollIntoViewIfNeeded()
    const tap = await centerOf(handle('c'))
    await page.touchscreen.tap(tap.x, tap.y)
    await expect(page.getByRole('dialog')).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(page.getByRole('dialog')).toHaveCount(0)

    // 拖到另一层的卡片上：并入该层。
    await card('a').scrollIntoViewIfNeeded()
    const from = await centerOf(handle('c'))
    await touch('touchStart', from)
    await moveTo(from, from)
    const to = await centerOf(card('a'))
    await moveTo(from, to)
    // 悬停落点高亮，预览跟手且不会成为第二张可查询的卡片。
    await expect(card('a')).toHaveAttribute('data-drag-over', 'true')
    await expect(page.locator('[data-slot="target-card"]')).toHaveCount(4)
    await touch('touchEnd')
    await expect(lanes).toHaveCount(2)
    await expect(page.locator('[data-slot="target-lane"][data-priority="3"] [data-slot="target-card"]')).toHaveCount(2)
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(page.locator('[data-slot="target-card"]')).toHaveCount(4)
    await expect(page.locator('[data-drag-over]')).toHaveCount(0)

    // 拖向屏幕底部：页面自动滚动，直到停用区露出，再放进去。
    await card('b').scrollIntoViewIfNeeded()
    const start = await centerOf(handle('b'))
    await touch('touchStart', start)
    const footerBox = (await footer.boundingBox())!
    const edge = { x: start.x, y: footerBox.y + footerBox.height / 2 }
    await moveTo(start, edge)
    await expect
      .poll(async () => {
        const dockBox = (await dock.boundingBox())!
        return dockBox.y + dockBox.height <= (await footer.boundingBox())!.y
      })
      .toBe(true)
    const dockPoint = await centerOf(dock)
    await moveTo(edge, dockPoint)
    await touch('touchEnd')
    await expect(dock.locator('[data-slot="target-card"]')).toHaveCount(2)
    await expect(lanes).toHaveCount(1)
    expect(await main.evaluate((element) => element.scrollTop)).toBeGreaterThan(0)
  })
})

test('Destination provider options filter by route purpose and keep readable names on mismatched targets', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  const providers = [
    geometryProvider('provider-devin-uuid', 'Devin', ['inference']),
    geometryProvider('provider-antigravity-uuid', 'Antigravity3', ['inference', 'web_search']),
    geometryProvider('provider-staged-uuid', 'Staged Search', ['web_search'], { is_enabled: false }),
    geometryProvider('provider-empty-uuid', 'Empty Provider', []),
    geometryProvider('provider-image-uuid', 'Image Studio', ['image_generation']),
  ]
  const saved = {
    id: 'mismatched-route',
    model_id: 'mismatched-route',
    display_name: 'Mismatched route',
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: [],
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      {
        id: 'target-devin',
        model_id: 'mismatched-route',
        provider_id: 'provider-devin-uuid',
        model: 'devin-chat',
        enabled: true,
        priority: 1,
        first_token_timeout_ms: 60_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        thinking_level_map: [],
        route_purposes: ['inference'],
        purpose_mismatch: false,
        created_at: '2026-08-17T00:00:00Z',
      },
    ],
  }
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
  await page.route('**/api/v1/providers/provider-devin-uuid/models', (route) =>
    route.fulfill({
      json: {
        data: {
          ...routePage([
            { id: 'devin-chat', name: 'Devin Chat', available: true, route_purposes: ['inference'], specification: {} },
          ]),
        },
      },
    }),
  )
  await page.route('**/api/v1/providers/provider-antigravity-uuid/models', (route) =>
    route.fulfill({
      json: {
        data: {
          ...routePage([
            {
              id: 'antigravity-search',
              name: 'Antigravity Search',
              available: true,
              route_purposes: ['web_search'],
              specification: {},
            },
          ]),
        },
      },
    }),
  )
  await page.route('**/api/v1/providers/provider-antigravity-uuid/model?*', (route) =>
    route.fulfill({ json: { data: { id: 'antigravity-search', metadata: {}, thinking_level_map: [] } } }),
  )
  await page.route('**/api/v1/models/mismatched-route', (route) => route.fulfill({ json: { data: saved } }))
  await page.route('**/api/v1/models/mismatched-route/target-statuses', (route) =>
    route.fulfill({ json: { data: routePage([]) } }),
  )

  await page.goto('/models/new')
  const purposeSelect = page.getByRole('combobox', { name: 'Purpose', exact: true })
  const addDestination = page.getByRole('button', { name: 'Add destination', exact: true })
  const dialog = page.getByRole('dialog')

  for (const [purposeLabel, expectedOptions] of [
    ['Inference', ['Devin', 'Antigravity3']],
    ['Web Search', ['Antigravity3', /Staged Search.*Disabled/]],
    ['Image Generation', ['Image Studio']],
  ] as const) {
    if (purposeLabel !== 'Inference') {
      await purposeSelect.click()
      await page.getByRole('option', { name: purposeLabel, exact: true }).click()
    }
    await addDestination.click()
    await expect(
      dialog.getByText(`Only providers with available models for ${purposeLabel} are listed.`, { exact: true }),
    ).toBeVisible()
    const providerBox = dialog.getByRole('combobox', { name: 'Destination 1 provider', exact: true })
    await providerBox.click()
    await expect(dialog.getByRole('option')).toHaveText([...expectedOptions])
    await page.keyboard.press('Escape')
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).click()
    await expect(dialog).toHaveCount(0)
  }

  // Restore default purpose so the draft is clean before navigating to the saved route.
  await purposeSelect.click()
  await page.getByRole('option', { name: 'Inference', exact: true }).click()

  await page.goto('/models/mismatched-route')
  const card = page.locator('[data-slot="target-card"]')
  await expect(card).toContainText('Devin Chat')
  await expect(card).toContainText('Devin')
  await purposeSelect.click()
  await page.getByRole('option', { name: 'Web Search', exact: true }).click()

  await page.getByRole('button', { name: 'Edit destination 1', exact: true }).click()
  const providerBox = dialog.getByRole('combobox', { name: 'Destination 1 provider', exact: true })
  await expect(providerBox).toBeEnabled()
  await expect(providerBox).toHaveValue('Devin')
  await expect(providerBox).not.toHaveClass(/font-technical/)
  await expect(dialog.getByRole('status')).toHaveText(
    'No models from this provider support the selected purpose. Choose another provider or change the purpose.',
  )
  await providerBox.click()
  await expect(dialog.getByRole('option')).toHaveText(['Antigravity3', /Staged Search.*Disabled/])
  await dialog.getByRole('option', { name: 'Antigravity3', exact: true }).click()
  await expect(providerBox).toHaveValue('Antigravity3')

  const modelBox = dialog.getByRole('combobox', { name: 'Destination 1 model', exact: true })
  await expect(modelBox).toBeEnabled()
  await modelBox.click()
  await dialog.getByRole('option', { name: /Antigravity Search/ }).click()
  await expect(dialog.getByRole('status')).toHaveCount(0)
  await dialog.getByRole('button', { name: 'Confirm', exact: true }).click()
  await expect(dialog).toHaveCount(0)
  await expect(card).toContainText('Antigravity Search')
  await expect(card).toContainText('Antigravity3')
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`Destination provider combobox disables with recovery guidance when no provider supports the purpose (${locale}, 320px)`, async ({
    page,
  }) => {
    const zh = locale === 'zh-CN'
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 320, height: 800 })
    const providers = [
      geometryProvider('provider-devin-uuid', 'Devin', ['inference']),
      geometryProvider('provider-empty-uuid', 'Empty Provider', []),
    ]
    const unconfigured = {
      id: 'unconfigured-route',
      model_id: 'unconfigured-route',
      display_name: 'Unconfigured route',
      balance: 'traffic_equalization',
      purpose: null,
      web_search_bound: false,
      is_enabled: true,
      supported_thinking_levels: [],
      created_at: '2026-08-17T00:00:00Z',
      targets: [
        {
          id: 'target-devin',
          model_id: 'unconfigured-route',
          provider_id: 'provider-devin-uuid',
          model: 'devin-chat',
          enabled: true,
          priority: 1,
          first_token_timeout_ms: 60_000,
          target_retry_budget: 5,
          target_cooldown_ms: 120_000,
          thinking_level_map: [],
          route_purposes: ['inference'],
          purpose_mismatch: true,
          created_at: '2026-08-17T00:00:00Z',
        },
      ],
    }
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
    await page.route('**/api/v1/providers/provider-devin-uuid/models', (route) =>
      route.fulfill({
        json: {
          data: {
            ...routePage([
              {
                id: 'devin-chat',
                name: 'Devin Chat',
                available: true,
                route_purposes: ['inference'],
                specification: {},
              },
            ]),
          },
        },
      }),
    )
    await page.route('**/api/v1/models/unconfigured-route', (route) => route.fulfill({ json: { data: unconfigured } }))
    await page.route('**/api/v1/models/unconfigured-route/target-statuses', (route) =>
      route.fulfill({ json: { data: routePage([]) } }),
    )

    const purposeSelect = page.getByRole('combobox', { name: zh ? '用途' : 'Purpose', exact: true })
    const dialog = page.getByRole('dialog')
    const providerBox = dialog.getByRole('combobox', {
      name: zh ? '请求目标 1 的供应商' : 'Destination 1 provider',
      exact: true,
    })
    const modelBox = dialog.getByRole('combobox', {
      name: zh ? '请求目标 1 的模型' : 'Destination 1 model',
      exact: true,
    })
    const noProvidersMessage = zh
      ? '没有供应商包含支持「联网搜索」的可用模型。请同步或配置供应商模型，或更改用途。'
      : 'No providers have available models for Web Search. Sync or configure provider models, or change the purpose.'
    const selectFirstMessage = zh
      ? '请先选择用途，再选择供应商和模型。'
      : 'Select a purpose first to choose a provider and model.'

    await page.goto('/models/new')
    await purposeSelect.click()
    await page.getByRole('option', { name: zh ? '联网搜索' : 'Web Search', exact: true }).click()
    await page.getByRole('button', { name: zh ? '添加请求目标' : 'Add destination', exact: true }).click()
    await expect(providerBox).toBeDisabled()
    await expect(modelBox).toBeDisabled()
    await expect(dialog.getByRole('status')).toHaveCount(1)
    await expect(dialog.getByRole('status')).toHaveText(noProvidersMessage)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
    await dialog.getByRole('button', { name: zh ? '取消' : 'Cancel', exact: true }).click()

    await purposeSelect.click()
    await page.getByRole('option', { name: zh ? '对话推理' : 'Inference', exact: true }).click()

    await page.goto('/models/unconfigured-route')
    await expect(page.locator('[data-slot="target-card"]')).toContainText('Devin Chat')
    await page.getByRole('button', { name: zh ? '编辑请求目标 1' : 'Edit destination 1', exact: true }).click()
    await expect(providerBox).toBeDisabled()
    await expect(providerBox).toHaveValue('Devin')
    await expect(providerBox).not.toHaveClass(/font-technical/)
    await expect(modelBox).toBeDisabled()
    await expect(dialog.getByRole('status')).toHaveCount(1)
    await expect(dialog.getByRole('status')).toHaveText(selectFirstMessage)
    await dialog.getByRole('button', { name: zh ? '取消' : 'Cancel', exact: true }).click()

    await purposeSelect.click()
    await page.getByRole('option', { name: zh ? '联网搜索' : 'Web Search', exact: true }).click()
    await page.getByRole('button', { name: zh ? '编辑请求目标 1' : 'Edit destination 1', exact: true }).click()
    await expect(providerBox).toBeDisabled()
    await expect(providerBox).toHaveValue('Devin')
    await expect(modelBox).toBeDisabled()
    await expect(dialog.getByRole('status')).toHaveCount(1)
    await expect(dialog.getByRole('status')).toHaveText(noProvidersMessage)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}

test('Model editor pools same-model accounts, deduplicates strategy labels, and applies shared vs custom group config', async ({
  page,
}) => {
  const providers = [
    geometryProvider('pool-a', 'Antigravity 1', ['inference'], {
      account_hold: { reason: 'appeal_required', held_at: '2026-08-17T00:00:00Z', updated_at: '2026-08-17T00:00:00Z' },
    }),
    geometryProvider('pool-b', 'Antigravity 2'),
    geometryProvider('pool-c', 'Antigravity 3'),
    geometryProvider('pool-d', 'Antigravity 4'),
  ]
  const thinkingMap = (mediumEffort: string) =>
    (['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'] as const).map((level) => ({
      level,
      control: level === 'medium' ? { type: 'effort', value: mediumEffort } : { type: 'hidden' },
      source: 'overridden',
    }))
  const target = (
    id: string,
    provider_id: string,
    model: string,
    priority: number,
    timeoutMs: number,
    config_mode: 'shared' | 'custom',
    mediumEffort: string,
  ) => ({
    id,
    model_id: 'pooled-route',
    provider_id,
    model,
    route_purposes: ['inference'],
    enabled: true,
    priority,
    first_token_timeout_ms: timeoutMs,
    target_retry_budget: 5,
    target_cooldown_ms: 120_000,
    config_mode,
    created_at: '2026-08-17T00:00:00Z',
    thinking_level_map: thinkingMap(mediumEffort),
  })
  const saved = {
    id: 'pooled-route',
    model_id: 'pooled-route',
    display_name: 'Pooled Neon',
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: ['medium'],
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      target('t1', 'pool-a', 'gemini-4-neon', 20, 300_000, 'shared', 'medium'),
      target('t2', 'pool-b', 'gemini-4-neon', 20, 300_000, 'shared', 'medium'),
      target('t3', 'pool-c', 'gemini-4-neon', 20, 60_000, 'custom', 'low'),
      target('t4', 'pool-a', 'claude-fallback', 10, 120_000, 'shared', 'medium'),
    ],
  }
  const summary = {
    id: 'gemini-4-neon',
    name: 'Gemini 4 Neon',
    available: true,
    route_purposes: ['inference'],
    specification: { modalities: { input: ['text'], output: ['text'] }, reasoning_efforts: ['low', 'medium', 'high'] },
  }

  let savedPayload:
    | {
        targets?: Array<{ provider_id: string; model?: string; first_token_timeout_ms?: number; config_mode?: string }>
      }
    | undefined
  let regenPayload: Record<string, unknown> | undefined
  const upgrade = { ...summary, id: 'gemini-4.1-neon', name: 'Gemini 4.1 Neon' }
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
  await page.route('**/api/v1/providers/*/models', (route) => {
    const models = [summary, { ...upgrade, available: !route.request().url().includes('/pool-c/') }]
    return route.fulfill({ json: { data: { ...routePage(models) } } })
  })
  await page.route('**/api/v1/providers/*/model?*', (route) =>
    route.fulfill({
      json: {
        data: {
          id: upgrade.id,
          metadata: { reasoning_efforts: ['low', 'medium', 'high'] },
          thinking_level_map: thinkingMap('medium'),
        },
      },
    }),
  )
  await page.route('**/api/v1/models/pooled-route', (route) => {
    if (route.request().method() === 'PATCH') {
      savedPayload = route.request().postDataJSON()
      return route.fulfill({ json: { data: saved } })
    }
    return route.fulfill({ json: { data: saved } })
  })
  await page.route('**/api/v1/models/pooled-route/target-statuses', (route) =>
    route.fulfill({
      json: {
        data: routePage(
          saved.targets.map((item) => ({
            target_id: item.id,
            backend_kind: 'provider',
            provider_id: item.provider_id,
            model: item.model,
            state: 'available',
            credential_invalid: false,
            allowance_suspended: item.id === 't2',
            cooldown_remaining_ms: null,
          })),
        ),
      },
    }),
  )
  await page.route('**/api/v1/models/pooled-route/target-groups/thinking-map/regenerate', (route) => {
    regenPayload = route.request().postDataJSON()
    const nextTargets = saved.targets.map((item) =>
      item.model === 'gemini-4-neon' && (item.config_mode === 'shared' || regenPayload?.include_custom)
        ? { ...item, thinking_level_map: thinkingMap('high') }
        : item,
    )
    return route.fulfill({ json: { data: { ...saved, targets: nextTargets } } })
  })

  await page.setViewportSize({ width: 1280, height: 900 })
  await page.goto('/models/pooled-route')

  const laneStack = page.locator('[data-slot="target-lane-stack"]')
  await expect(laneStack.locator('[data-slot="target-lane"]')).toHaveCount(2)
  await expect(laneStack.locator('[data-slot="target-model-group"][data-model="gemini-4-neon"]')).toHaveCount(1)

  // 策略标签只在顶部客户端模型区出现一次，请求目标画布中不重复出现；画布也不泄露原始 priority 整数 20/10。
  await expect(page.getByText('Traffic equalization', { exact: true })).toHaveCount(1)
  await expect(laneStack).not.toContainText('Traffic equalization')
  await expect(laneStack).not.toContainText('Latency preference')
  await expect(laneStack).not.toContainText('priority 20')

  // 同一挂起账号的独立目标和池内目标都不能因未冷却而显示正常。
  const neonGroup = laneStack.locator('[data-slot="target-model-group"][data-model="gemini-4-neon"]')
  const cards = neonGroup.locator('[data-slot="target-card"]')
  await expect(laneStack.getByRole('button', { name: 'Appeal required' })).toHaveCount(2)
  for (const [name, label, tone] of [
    ['Antigravity 1', 'Appeal required', 'warning'],
    ['Antigravity 2', 'Allowance paused', 'warning'],
    ['Antigravity 3', 'Available', 'healthy'],
  ]) {
    const card = cards.filter({ hasText: name })
    const mark = card.getByRole('button', { name: label, exact: true })
    await expect(mark).toHaveAttribute('data-tone', tone)
    // A compact mark keeps an accessible label without printing the full status in the row.
    const markBox = await mark.boundingBox()
    expect(markBox!.width).toBeLessThanOrEqual(markBox!.height)
    await mark.hover()
    await expect(page.getByRole('tooltip', { name: label, exact: true })).toBeVisible()
  }

  // 打开模型组配置抽屉：修改共享超时 300s → 180s（不勾选覆盖独立），并触发组级重新生成思考映射。
  await expect(neonGroup.locator('[data-slot="target-card"][data-config-mode="custom"]')).toHaveCount(1)
  await neonGroup.getByRole('button', { name: 'Group config', exact: true }).click()

  const groupSheet = page.locator('[data-slot="group-config-sheet"]')
  await expect(groupSheet).toBeVisible()
  await groupSheet.getByRole('button', { name: 'Regenerate group map', exact: true }).click()
  await expect
    .poll(() => regenPayload)
    .toEqual({
      enabled: true,
      priority: 20,
      model: 'gemini-4-neon',
      provider_type: 'openai-compatible',
      include_custom: false,
    })

  const upstream = groupSheet.getByRole('combobox', { name: 'Upstream model' })
  await upstream.fill('4.1')
  await page.getByRole('option', { name: /Gemini 4.1 Neon/ }).click()
  await expect(upstream).toHaveValue(upgrade.name)
  await expect(groupSheet.getByRole('button', { name: 'Regenerate group map' })).toHaveCount(0)
  await groupSheet.getByRole('checkbox').check()
  await expect(groupSheet.getByRole('button', { name: 'Apply to group' })).toBeDisabled()
  await groupSheet.getByRole('checkbox').uncheck()
  await groupSheet.getByLabel('First token timeout').fill('180')
  await groupSheet.getByRole('button', { name: 'Apply to group', exact: true }).click()
  await expect(groupSheet).toHaveCount(0)

  // 只有跟随组配置的账号切换模型，独立账号仍绑定原模型。
  await expect(neonGroup.locator('[data-slot="target-card"]')).toHaveCount(1)
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(() => savedPayload?.targets).toBeDefined()
  const byTarget = Object.fromEntries(
    (savedPayload?.targets ?? []).map((item) => [
      `${item.provider_id}:${item.model}:${item.config_mode}`,
      item.first_token_timeout_ms,
    ]),
  )
  expect(byTarget['pool-a:gemini-4.1-neon:shared']).toBe(180_000)
  expect(byTarget['pool-b:gemini-4.1-neon:shared']).toBe(180_000)
  expect(byTarget['pool-c:gemini-4-neon:custom']).toBe(60_000)
  expect(byTarget['pool-a:claude-fallback:shared']).toBe(120_000)

  // 等待首次保存完成跳转回列表页，再重新进入编辑页测试勾选覆盖独立配置 + 批量加账号。
  await expect(page).toHaveURL(/\/models$/)
  await page.goto('/models/pooled-route')
  await expect(neonGroup.locator('[data-slot="target-card"][data-config-mode="custom"]')).toHaveCount(1)
  await neonGroup.getByRole('button', { name: 'Group config', exact: true }).click()
  await expect(groupSheet).toBeVisible()
  await groupSheet.getByRole('checkbox').check()
  await groupSheet.getByLabel('First token timeout').fill('240')
  await groupSheet.getByRole('button', { name: 'Apply to group', exact: true }).click()
  await expect(neonGroup.locator('[data-slot="target-card"][data-config-mode="custom"]')).toHaveCount(0)

  // 批量加账号：把 pool-d 一键加入 gemini-4-neon 组，自动继承 240s + shared。
  await neonGroup.getByRole('button', { name: 'Add accounts', exact: true }).click()
  const batchSheet = page.locator('[data-slot="batch-add-sheet"]')
  await expect(batchSheet).toBeVisible()
  await batchSheet.getByText('Antigravity 4').click()
  await batchSheet.locator('button[type="button"]').filter({ hasText: /Add 1/ }).click()
  await expect(batchSheet).toHaveCount(0)
  await expect(neonGroup.locator('[data-slot="target-card"]')).toHaveCount(4)

  savedPayload = undefined
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(() => savedPayload?.targets?.length).toBe(5)
  const poolD = savedPayload?.targets?.find((item) => item.provider_id === 'pool-d')
  expect(poolD?.config_mode).toBe('shared')
  expect(poolD?.first_token_timeout_ms).toBe(240_000)
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`Model editor layer stats deduplicate accounts shared across model groups (${locale})`, async ({ page }) => {
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    const zh = locale === 'zh-CN'
    const providers = [geometryProvider('opencode', 'OpenCode'), geometryProvider('openrouter', 'OpenRouter')]
    const target = (id: string, provider_id: string, model: string, model_name: string, priority: number) => ({
      id,
      model_id: 'shared-account-route',
      provider_id,
      model,
      model_name,
      route_purposes: ['inference'],
      enabled: true,
      priority,
      first_token_timeout_ms: 120_000,
      target_retry_budget: 5,
      target_cooldown_ms: 120_000,
      config_mode: 'shared',
      created_at: '2026-08-17T00:00:00Z',
      thinking_level_map: [],
    })
    const saved = {
      id: 'shared-account-route',
      model_id: 'shared-account-route',
      display_name: 'Shared Account Route',
      balance: 'traffic_equalization',
      purpose: 'inference',
      web_search_bound: false,
      is_enabled: true,
      supported_thinking_levels: [],
      created_at: '2026-08-17T00:00:00Z',
      targets: [
        target('t1', 'opencode', 'big-pickle', 'Big Pickle', 20),
        target('t2', 'opencode', 'flint-40b-free', 'Flint 40B Free', 20),
        target('t3', 'opencode', 'model-c', 'Model C', 10),
        target('t4', 'openrouter', 'model-c', 'Model C', 10),
        target('t5', 'opencode', 'model-d', 'Model D', 10),
        target('t6', 'opencode', 'model-e', 'Model E', 0),
      ],
    }

    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
    await page.route('**/api/v1/providers/*/models', (route) => route.fulfill({ json: { data: { ...routePage([]) } } }))
    await page.route('**/api/v1/models/shared-account-route', (route) => route.fulfill({ json: { data: saved } }))
    await page.route('**/api/v1/models/shared-account-route/target-statuses', (route) =>
      route.fulfill({ json: { data: routePage([]) } }),
    )

    await page.setViewportSize({ width: 1280, height: 900 })
    await page.goto('/models/shared-account-route')

    const lanes = page.locator('[data-slot="target-lane-stack"] [data-slot="target-lane"]')
    await expect(lanes).toHaveCount(3)
    await expect(lanes.nth(0).locator('[data-slot="target-lane-stats"]')).toHaveText(
      zh ? '2 模型组 · 1 账号' : '2 model groups · 1 account',
    )
    await expect(lanes.nth(1).locator('[data-slot="target-lane-stats"]')).toHaveText(
      zh ? '2 模型组 · 2 账号' : '2 model groups · 2 accounts',
    )
    await expect(lanes.nth(2).locator('[data-slot="target-lane-stats"]')).toHaveText(zh ? '1 账号' : '1 account')
  })
}

test('Model editor separates same model across different provider types into independent groups', async ({ page }) => {
  const providers = [
    geometryProvider('ag-a', 'Antigravity A', ['inference'], { vendor: 'antigravity', protocol: 'google-gemini' }),
    geometryProvider('ag-b', 'Antigravity B', ['inference'], { vendor: 'antigravity', protocol: 'google-gemini' }),
    geometryProvider('or-a', 'OpenRouter A', ['inference'], { vendor: 'openrouter', protocol: 'openai-compatible' }),
  ]
  const descriptors = [
    { provider_id: 'antigravity', display_name: 'Antigravity' },
    { provider_id: 'openrouter', display_name: 'OpenRouter' },
  ]
  const summary = {
    id: 'gemini-2.5-pro',
    name: 'Gemini 2.5 Pro',
    available: true,
    route_purposes: ['inference'],
    specification: { context_window_tokens: 1_000_000, input_modalities: ['text', 'image'] },
  }
  const thinkingMap = (effort: string) => [
    { level: 'off', source: 'default', control: { type: 'hidden' } },
    { level: 'minimal', source: 'default', control: { type: 'hidden' } },
    { level: 'low', source: 'default', control: { type: 'hidden' } },
    { level: 'medium', source: 'default', control: { type: 'effort', value: effort } },
    { level: 'high', source: 'default', control: { type: 'hidden' } },
    { level: 'xhigh', source: 'default', control: { type: 'hidden' } },
    { level: 'max', source: 'default', control: { type: 'hidden' } },
  ]
  const target = (id: string, provider_id: string, timeoutMs: number) => ({
    id,
    model_id: 'cross-type-route',
    provider_id,
    model: 'gemini-2.5-pro',
    model_name: 'Gemini 2.5 Pro',
    route_purposes: ['inference'],
    enabled: true,
    priority: 10,
    first_token_timeout_ms: timeoutMs,
    target_retry_budget: 5,
    target_cooldown_ms: 120_000,
    config_mode: 'shared',
    created_at: '2026-08-17T00:00:00Z',
    thinking_level_map: thinkingMap('medium'),
  })
  const saved = {
    id: 'cross-type-route',
    model_id: 'cross-type-route',
    display_name: 'Cross Type Route',
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: ['medium'],
    created_at: '2026-08-17T00:00:00Z',
    targets: [target('t1', 'ag-a', 300_000), target('t2', 'ag-b', 300_000), target('t3', 'or-a', 120_000)],
  }

  let regenPayload: Record<string, unknown> | undefined
  const upgrade = { ...summary, id: 'gemini-3-pro', name: 'Gemini 3 Pro' }
  let savedPayload:
    | {
        targets?: {
          provider_id: string
          model: string
          first_token_timeout_ms: number
          thinking_level_map: ReturnType<typeof thinkingMap>
        }[]
      }
    | undefined
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
  await page.route('**/api/v1/vendors', (route) => route.fulfill({ json: { data: routePage(descriptors) } }))
  await page.route('**/api/v1/providers/*/models', (route) => {
    const models = route.request().url().includes('/or-a/') ? [summary] : [summary, upgrade]
    return route.fulfill({ json: { data: { ...routePage(models) } } })
  })
  await page.route(
    '**/api/v1/providers/ag-b/models',
    (route) => route.fulfill({ status: 503, json: { error: 'Inventory unavailable' } }),
    { times: 1 },
  )
  await page.route('**/api/v1/providers/*/model?*', (route) =>
    route.fulfill({
      json: {
        data: {
          id: upgrade.id,
          metadata: { reasoning_efforts: ['low', 'medium', 'high'] },
          thinking_level_map: thinkingMap('high'),
        },
      },
    }),
  )
  await page.route('**/api/v1/models/cross-type-route', (route) => {
    if (route.request().method() === 'PATCH') {
      savedPayload = route.request().postDataJSON()
      return route.fulfill({ json: { data: saved } })
    }
    return route.fulfill({ json: { data: saved } })
  })
  await page.route('**/api/v1/models/cross-type-route/target-statuses', (route) =>
    route.fulfill({ json: { data: routePage([]) } }),
  )
  await page.route('**/api/v1/models/cross-type-route/target-groups/thinking-map/regenerate', (route) => {
    regenPayload = route.request().postDataJSON()
    return route.fulfill({ json: { data: saved } })
  })

  await page.setViewportSize({ width: 1280, height: 900 })
  await page.goto('/models/cross-type-route')

  const lane = page.locator('[data-slot="target-lane"]').first()
  const modelGroups = lane.locator('[data-slot="target-model-group"][data-model="gemini-2.5-pro"]')
  await expect(modelGroups).toHaveCount(2)

  const agGroup = lane.locator('[data-slot="target-model-group"][data-provider-type="antigravity"]')
  const orGroup = lane.locator('[data-slot="target-model-group"][data-provider-type="openrouter"]')
  await expect(agGroup).toHaveAttribute('data-pooled', 'true')
  await expect(agGroup.locator('[data-slot="target-card"]')).toHaveCount(2)
  await expect(agGroup.locator('[data-slot="target-provider-type"]')).toHaveText('Antigravity')

  await expect(orGroup).toHaveAttribute('data-pooled', 'false')
  await expect(orGroup.locator('[data-slot="target-card"]')).toHaveCount(1)
  await expect(orGroup.locator('[data-slot="target-provider-type"]')).toHaveText('OpenRouter')
  await expect(orGroup.getByRole('button', { name: 'Group config', exact: true })).toHaveCount(0)

  await agGroup.getByRole('button', { name: 'Group config', exact: true }).click()
  const groupSheet = page.locator('[data-slot="group-config-sheet"]')
  await expect(groupSheet).toBeVisible()
  await expect(groupSheet.locator('[data-slot="group-provider-type"]')).toHaveText('Antigravity')
  await expect(groupSheet.getByRole('alert')).toContainText('Antigravity B')
  await expect(groupSheet.getByRole('combobox', { name: 'Upstream model' })).toBeDisabled()
  await groupSheet.getByRole('button', { name: 'Retry' }).click()
  await expect(groupSheet.getByRole('combobox', { name: 'Upstream model' })).toBeEnabled()
  await groupSheet.getByRole('button', { name: 'Regenerate group map', exact: true }).click()
  await expect
    .poll(() => regenPayload)
    .toEqual({
      enabled: true,
      priority: 10,
      model: 'gemini-2.5-pro',
      provider_type: 'antigravity',
      include_custom: false,
    })

  const upstream = groupSheet.getByRole('combobox', { name: 'Upstream model' })
  await upstream.click()
  await page.getByRole('option', { name: /Gemini 3 Pro/ }).click()
  await expect(upstream).toHaveValue(upgrade.name)
  await groupSheet.getByRole('button', { name: 'Cancel' }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Discard changes' }).click()
  await expect(modelGroups).toHaveCount(2)
  await agGroup.getByRole('button', { name: 'Group config', exact: true }).click()
  await expect(upstream).toHaveValue(summary.name)
  await upstream.click()
  await page.getByRole('option', { name: /Gemini 3 Pro/ }).click()
  await groupSheet.getByLabel('First token timeout').fill('210')
  await groupSheet.getByRole('button', { name: 'Apply to group', exact: true }).click()
  await expect(groupSheet).toHaveCount(0)
  await expect(orGroup).toContainText('120s')

  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(() => savedPayload?.targets).toBeDefined()
  const timeouts = Object.fromEntries(
    (savedPayload?.targets ?? []).map((item) => [item.provider_id, item.first_token_timeout_ms]),
  )
  expect(timeouts['ag-a']).toBe(210_000)
  expect(timeouts['ag-b']).toBe(210_000)
  expect(timeouts['or-a']).toBe(120_000)
  expect(savedPayload?.targets?.map((item) => item.model)).toEqual([upgrade.id, upgrade.id, summary.id])
  expect(savedPayload?.targets?.map((item) => item.thinking_level_map[3].control.value)).toEqual([
    'high',
    'high',
    'medium',
  ])
})

test('Batch add sheet filters strictly to same provider type accounts that have the target model', async ({ page }) => {
  const providers = [
    geometryProvider('ag-a', 'Antigravity A', ['inference'], { vendor: 'antigravity', protocol: 'google-gemini' }),
    geometryProvider('ag-b', 'Antigravity B', ['inference'], { vendor: 'antigravity', protocol: 'google-gemini' }),
    geometryProvider('ag-c', 'Antigravity C', ['inference'], { vendor: 'antigravity', protocol: 'google-gemini' }),
    geometryProvider('or-d', 'OpenRouter D', ['inference'], { vendor: 'openrouter', protocol: 'openai-compatible' }),
    geometryProvider('cc-e', 'Claude Code E', ['inference'], { vendor: 'claude-code', protocol: 'anthropic-messages' }),
  ]
  const descriptors = [
    { provider_id: 'antigravity', display_name: 'Antigravity' },
    { provider_id: 'openrouter', display_name: 'OpenRouter' },
    { provider_id: 'claude-code', display_name: 'Claude Code' },
  ]
  const geminiPro = { id: 'gemini-2.5-pro', name: 'Gemini 2.5 Pro', available: true, route_purposes: ['inference'] }
  const geminiFlash = {
    id: 'gemini-2.5-flash',
    name: 'Gemini 2.5 Flash',
    available: true,
    route_purposes: ['inference'],
  }
  const inventories: Record<string, (typeof geminiPro)[]> = {
    'ag-a': [geminiPro],
    'ag-b': [geminiPro, geminiFlash],
    'ag-c': [geminiFlash],
    'or-d': [geminiPro],
    'cc-e': [geminiPro],
  }
  const saved = {
    id: 'batch-filter-route',
    model_id: 'batch-filter-route',
    display_name: 'Batch Filter Route',
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: [],
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      {
        id: 't1',
        model_id: 'batch-filter-route',
        provider_id: 'ag-a',
        model: 'gemini-2.5-pro',
        model_name: 'Gemini 2.5 Pro',
        route_purposes: ['inference'],
        enabled: true,
        priority: 10,
        first_token_timeout_ms: 180_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        config_mode: 'shared',
        created_at: '2026-08-17T00:00:00Z',
        thinking_level_map: [],
      },
      {
        id: 't2',
        model_id: 'batch-filter-route',
        provider_id: 'or-d',
        model: 'gemini-2.5-pro',
        model_name: 'Gemini 2.5 Pro',
        route_purposes: ['inference'],
        enabled: true,
        priority: 5,
        first_token_timeout_ms: 120_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        config_mode: 'shared',
        created_at: '2026-08-17T00:00:00Z',
        thinking_level_map: [],
      },
    ],
  }

  const fetchedModelProviderIds: string[] = []
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
  await page.route('**/api/v1/vendors', (route) => route.fulfill({ json: { data: routePage(descriptors) } }))
  await page.route('**/api/v1/providers/*/models', (route) => {
    const match = /\/api\/v1\/providers\/([^/]+)\/models/.exec(route.request().url())
    const providerId = match?.[1] ?? ''
    fetchedModelProviderIds.push(providerId)
    return route.fulfill({ json: { data: { ...routePage(inventories[providerId] ?? []) } } })
  })
  await page.route('**/api/v1/models/batch-filter-route', (route) => route.fulfill({ json: { data: saved } }))
  await page.route('**/api/v1/models/batch-filter-route/target-statuses', (route) =>
    route.fulfill({ json: { data: routePage([]) } }),
  )

  await page.setViewportSize({ width: 1280, height: 900 })
  await page.goto('/models/batch-filter-route')

  // OpenRouter D 是该供应商类型的唯一账号，不展示「加账号」按钮。
  const orRow = page.locator('[data-slot="target-model-group"][data-provider-type="openrouter"]')
  await expect(orRow.getByRole('button', { name: 'Add accounts', exact: true })).toHaveCount(0)

  // 点击 Antigravity A 扁平行上的「加账号」，只拉取同类型待检供应商且只显示已有成员 A 与含该模型的 B。
  const agRow = page.locator('[data-slot="target-model-group"][data-provider-type="antigravity"]')
  await agRow.getByRole('button', { name: 'Add accounts', exact: true }).click()

  const batchSheet = page.locator('[data-slot="batch-add-sheet"]')
  await expect(batchSheet).toBeVisible()
  await expect(batchSheet.locator('[data-slot="batch-add-provider-type"]')).toHaveText('Antigravity')
  await expect(batchSheet).toContainText('Antigravity B')
  await expect(batchSheet).toContainText('Antigravity A')
  await expect(batchSheet).not.toContainText('Antigravity C')
  await expect(batchSheet).not.toContainText('OpenRouter D')
  await expect(batchSheet).not.toContainText('Claude Code E')
  expect(fetchedModelProviderIds).toEqual(expect.arrayContaining(['ag-b', 'ag-c']))
  expect(fetchedModelProviderIds).not.toContain('cc-e')
})

test('Single-account target renders as flat row and upgrades to pooled group when second same-type account is added', async ({
  page,
}) => {
  const providers = [
    geometryProvider('ag-1', 'Antigravity 1', ['inference'], { vendor: 'antigravity', protocol: 'google-gemini' }),
    geometryProvider('ag-2', 'Antigravity 2', ['inference'], { vendor: 'antigravity', protocol: 'google-gemini' }),
  ]
  const descriptors = [{ provider_id: 'antigravity', display_name: 'Antigravity' }]
  const summary = {
    id: 'gemini-2.5-pro',
    name: 'Gemini 2.5 Pro',
    available: true,
    route_purposes: ['inference'],
    specification: { context_window_tokens: 1_000_000, input_modalities: ['text', 'image'] },
  }
  const saved = {
    id: 'flat-to-pooled-route',
    model_id: 'flat-to-pooled-route',
    display_name: 'Flat to Pooled Route',
    balance: 'traffic_equalization',
    purpose: 'inference',
    web_search_bound: false,
    is_enabled: true,
    supported_thinking_levels: [],
    created_at: '2026-08-17T00:00:00Z',
    targets: [
      {
        id: 't1',
        model_id: 'flat-to-pooled-route',
        provider_id: 'ag-1',
        model: 'gemini-2.5-pro',
        model_name: 'Gemini 2.5 Pro',
        route_purposes: ['inference'],
        enabled: true,
        priority: 10,
        first_token_timeout_ms: 300_000,
        target_retry_budget: 5,
        target_cooldown_ms: 120_000,
        config_mode: 'shared',
        created_at: '2026-08-17T00:00:00Z',
        thinking_level_map: [],
      },
    ],
  }

  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
  await page.route('**/api/v1/vendors', (route) => route.fulfill({ json: { data: routePage(descriptors) } }))
  await page.route('**/api/v1/providers/*/models', (route) =>
    route.fulfill({ json: { data: { ...routePage([summary]) } } }),
  )
  await page.route('**/api/v1/providers/*/model?*', (route) =>
    route.fulfill({ json: { data: { id: 'gemini-2.5-pro', metadata: {}, thinking_level_map: [] } } }),
  )
  await page.route('**/api/v1/models/flat-to-pooled-route', (route) => route.fulfill({ json: { data: saved } }))
  await page.route('**/api/v1/models/flat-to-pooled-route/target-statuses', (route) =>
    route.fulfill({
      json: {
        data: routePage([
          {
            target_id: 't1',
            backend_kind: 'provider',
            provider_id: 'ag-1',
            model: 'gemini-2.5-pro',
            state: 'available',
            cooldown_remaining_ms: null,
          },
        ]),
      },
    }),
  )

  await page.setViewportSize({ width: 1280, height: 900 })
  await page.goto('/models/flat-to-pooled-route')

  const group = page.locator('[data-slot="target-model-group"][data-model="gemini-2.5-pro"]')
  await expect(group).toHaveAttribute('data-pooled', 'false')
  await expect(group.locator('[data-slot="target-drag-handle"]')).toHaveCount(1)
  await expect(group.locator('[data-slot="target-group-drag-handle"]')).toHaveCount(0)
  await expect(group.getByRole('button', { name: 'Group config', exact: true })).toHaveCount(0)
  await expect(group).toContainText('Gemini 2.5 Pro')
  await expect(group).toContainText('Antigravity 1')
  await expect(group).toContainText('300s')

  // 状态标识和编辑入口相互独立，点击标识不打开详情抽屉。
  const card = group.locator('[data-slot="target-card"]')
  const edit = card.getByRole('button', { name: 'Edit destination 1' })
  await expect(edit.getByRole('button')).toHaveCount(0)
  await card.getByRole('button', { name: 'Available' }).click()
  await expect(page.getByRole('tooltip', { name: 'Available' })).toBeVisible()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await edit.click()
  await expect(page.getByRole('dialog')).toBeVisible()
  await page.getByRole('button', { name: 'Confirm', exact: true }).click()
  await expect(page.getByRole('dialog')).toHaveCount(0)

  const add = group.getByRole('button', { name: 'Add accounts', exact: true })
  for (const width of [1280, 360, 320]) {
    await page.setViewportSize({ width, height: 800 })
    const info = (await card.boundingBox())!
    const name = (await card.getByText('Gemini 2.5 Pro', { exact: true }).boundingBox())!
    const button = (await add.boundingBox())!
    expect(info.width).toBeGreaterThan((await group.boundingBox())!.width * 0.9)
    expect(button.x).toBeGreaterThanOrEqual(name.x + name.width)
    expect(button.y).toBeLessThanOrEqual(name.y)
    expect(button.y + button.height).toBeGreaterThanOrEqual(name.y + name.height)
  }
  await card.getByText('Gemini 2.5 Pro', { exact: true }).click()
  await expect(page.locator('[data-slot="target-detail-sheet"]')).toBeVisible()
  await page.getByRole('button', { name: 'Confirm', exact: true }).click()

  // 通过加账号加入第 2 个同类型账号后，自动升级为多账号聚合组并继承 300s 配置。
  await add.click()
  const batchSheet = page.locator('[data-slot="batch-add-sheet"]')
  await expect(batchSheet).toBeVisible()
  await batchSheet.getByText('Antigravity 2').click()
  await batchSheet.locator('button[type="button"]').filter({ hasText: /Add 1/ }).click()
  await expect(batchSheet).toHaveCount(0)

  await expect(group).toHaveAttribute('data-pooled', 'true')
  await expect(group.locator('[data-slot="target-group-drag-handle"]')).toHaveCount(1)
  await expect(group.locator('[data-slot="target-card"]')).toHaveCount(2)
  await expect(group.getByRole('button', { name: 'Group config', exact: true })).toBeVisible()
  await expect(group).toContainText('2 accounts')
  await expect(group).toContainText('300s')

  // 短账号并排显示，点按其中一个仍只编辑对应的目标。
  await page.setViewportSize({ width: 360, height: 800 })
  const firstAccount = group.getByRole('button', { name: 'Edit destination 1', exact: true })
  const secondAccount = group.getByRole('button', { name: 'Edit destination 2', exact: true })
  const left = (await firstAccount.boundingBox())!
  const right = (await secondAccount.boundingBox())!
  expect(right.y).toBe(left.y)
  expect(right.x).toBeGreaterThanOrEqual(left.x + left.width)
  await secondAccount.click()
  await expect(page.getByRole('combobox', { name: 'Destination 2 provider' })).toHaveValue('Antigravity 2')
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`Disabled providers are clearly marked across model routing layers, dock, and sheets (${locale})`, async ({
    page,
  }) => {
    const zh = locale === 'zh-CN'
    const disabledProviderLabel = zh ? '供应商已禁用' : 'Provider disabled'
    const disabledStatusLabel = zh ? '已禁用' : 'Disabled'
    const availableLabel = zh ? '正常' : 'Available'
    const disabledNotice = zh
      ? '该供应商已禁用，重新启用前不会接收请求。'
      : 'This provider is disabled and will not receive requests until enabled.'

    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 1280, height: 900 })

    const providers = [
      geometryProvider('codex-disabled', 'OpenAI Codex kkyy', ['inference'], {
        vendor: 'codex',
        protocol: 'open-responses',
        is_enabled: false,
      }),
      geometryProvider('ag-active', 'Antigravity 1', ['inference'], {
        vendor: 'antigravity',
        protocol: 'gemini',
        is_enabled: true,
      }),
      geometryProvider('ag-disabled', 'Antigravity 2', ['inference'], {
        vendor: 'antigravity',
        protocol: 'gemini',
        is_enabled: false,
      }),
      geometryProvider('ag-batch-disabled', 'Antigravity 3', ['inference'], {
        vendor: 'antigravity',
        protocol: 'gemini',
        is_enabled: false,
      }),
    ]
    const descriptors = [
      { provider_id: 'codex', display_name: 'Codex' },
      { provider_id: 'antigravity', display_name: 'Antigravity' },
    ]
    const codexSummary = {
      id: 'gpt-6.3-astra',
      name: 'GPT-6.3-Astra',
      available: true,
      route_purposes: ['inference'],
      specification: {
        limit: { context: 272_000 },
        modalities: { input: ['text', 'image', 'audio'], output: ['text'] },
      },
    }
    const agSummary = {
      id: 'gemini-4-neon',
      name: 'Gemini 4 Neon',
      available: true,
      route_purposes: ['inference'],
      specification: {
        limit: { context: 512_000 },
        modalities: { input: ['text', 'image', 'video'], output: ['text'] },
      },
    }
    const saved = {
      id: 'disabled-provider-route',
      model_id: 'disabled-provider-route',
      display_name: 'Disabled Provider Route',
      balance: 'traffic_equalization',
      purpose: 'inference',
      web_search_bound: false,
      is_enabled: true,
      supported_thinking_levels: [],
      created_at: '2026-08-17T00:00:00Z',
      targets: [
        {
          id: 'target-flat-disabled',
          backend_kind: 'provider',
          purpose_mismatch: false,
          route_purposes: ['inference'],
          model_id: 'disabled-provider-route',
          provider_id: 'codex-disabled',
          model: 'gpt-6.3-astra',
          model_name: 'GPT-6.3-Astra',
          enabled: true,
          priority: 20,
          first_token_timeout_ms: 120_000,
          target_retry_budget: 5,
          target_cooldown_ms: 120_000,
          config_mode: 'shared',
          created_at: '2026-08-17T00:00:00Z',
          thinking_level_map: [],
        },
        {
          id: 'target-pool-active',
          backend_kind: 'provider',
          purpose_mismatch: false,
          route_purposes: ['inference'],
          model_id: 'disabled-provider-route',
          provider_id: 'ag-active',
          model: 'gemini-4-neon',
          model_name: 'Gemini 4 Neon',
          enabled: true,
          priority: 10,
          first_token_timeout_ms: 120_000,
          target_retry_budget: 5,
          target_cooldown_ms: 120_000,
          config_mode: 'shared',
          created_at: '2026-08-17T00:00:00Z',
          thinking_level_map: [],
        },
        {
          id: 'target-pool-disabled',
          backend_kind: 'provider',
          purpose_mismatch: false,
          route_purposes: ['inference'],
          model_id: 'disabled-provider-route',
          provider_id: 'ag-disabled',
          model: 'gemini-4-neon',
          model_name: 'Gemini 4 Neon',
          enabled: true,
          priority: 10,
          first_token_timeout_ms: 120_000,
          target_retry_budget: 5,
          target_cooldown_ms: 120_000,
          config_mode: 'shared',
          created_at: '2026-08-17T00:00:00Z',
          thinking_level_map: [],
        },
        {
          id: 'target-dock-disabled',
          backend_kind: 'provider',
          purpose_mismatch: false,
          route_purposes: ['inference'],
          model_id: 'disabled-provider-route',
          provider_id: 'codex-disabled',
          model: 'gpt-6.3-astra',
          model_name: 'GPT-6.3-Astra',
          enabled: false,
          priority: 0,
          first_token_timeout_ms: 120_000,
          target_retry_budget: 5,
          target_cooldown_ms: 120_000,
          config_mode: 'shared',
          created_at: '2026-08-17T00:00:00Z',
          thinking_level_map: [],
        },
      ],
    }

    let flatProviderDisabled = true
    await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(providers) } }))
    await page.route('**/api/v1/vendors', (route) => route.fulfill({ json: { data: routePage(descriptors) } }))
    await page.route('**/api/v1/providers/codex-disabled/models', (route) =>
      route.fulfill({ json: { data: { ...routePage([codexSummary]) } } }),
    )
    await page.route('**/api/v1/providers/ag-*/models', (route) =>
      route.fulfill({ json: { data: { ...routePage([agSummary]) } } }),
    )
    await page.route('**/api/v1/providers/*/model?*', (route) =>
      route.fulfill({ json: { data: { id: 'gpt-6.3-astra', metadata: {}, thinking_level_map: [] } } }),
    )
    await page.route('**/api/v1/models/disabled-provider-route', (route) => route.fulfill({ json: { data: saved } }))
    await page.route('**/api/v1/models/disabled-provider-route/target-statuses', (route) =>
      route.fulfill({
        json: {
          data: routePage([
            {
              target_id: 'target-flat-disabled',
              backend_kind: 'provider',
              provider_id: 'codex-disabled',
              model: 'gpt-6.3-astra',
              state: 'available',
              provider_disabled: flatProviderDisabled,
              credential_invalid: false,
              allowance_suspended: false,
              cooldown_remaining_ms: null,
            },
            {
              target_id: 'target-pool-active',
              backend_kind: 'provider',
              provider_id: 'ag-active',
              model: 'gemini-4-neon',
              state: 'available',
              provider_disabled: false,
              credential_invalid: false,
              allowance_suspended: false,
              cooldown_remaining_ms: null,
            },
            {
              target_id: 'target-pool-disabled',
              backend_kind: 'provider',
              provider_id: 'ag-disabled',
              model: 'gemini-4-neon',
              state: 'available',
              provider_disabled: true,
              credential_invalid: false,
              allowance_suspended: false,
              cooldown_remaining_ms: null,
            },
          ]),
        },
      }),
    )

    await page.goto('/models/disabled-provider-route')

    // 1. Flat single target with disabled provider shows neutral "Provider disabled" instead of green "Available".
    const flatCard = page.locator('[data-slot="target-card"][data-key="target-1"]')
    await expect(flatCard).toHaveAttribute('data-provider-disabled', 'true')
    await expect(flatCard.getByRole('button', { name: disabledProviderLabel })).toHaveAttribute('data-tone', 'neutral')

    // 2. Pooled group marks only the disabled account pill while enabled sibling remains healthy.
    const activePill = page.locator('[data-slot="target-card"][data-key="target-2"]')
    await expect(activePill).not.toHaveAttribute('data-provider-disabled', 'true')
    await expect(activePill.getByRole('button', { name: availableLabel })).toHaveAttribute('data-tone', 'healthy')

    const disabledPill = page.locator('[data-slot="target-card"][data-key="target-3"]')
    await expect(disabledPill).toHaveAttribute('data-provider-disabled', 'true')
    await expect(disabledPill.getByRole('button', { name: disabledProviderLabel })).toHaveAttribute(
      'data-tone',
      'neutral',
    )

    // 3. Disabled dock target also surfaces provider-disabled status.
    const dockCard = page.locator('[data-slot="target-card"][data-key="target-4"]')
    await expect(dockCard).toHaveAttribute('data-provider-disabled', 'true')
    await expect(dockCard.getByRole('button', { name: disabledProviderLabel })).toHaveAttribute('data-tone', 'neutral')

    const pooledGroup = page.locator('[data-slot="target-model-group"][data-model="gemini-4-neon"]')
    const config = pooledGroup.getByRole('button', { name: zh ? '组配置' : 'Group config', exact: true })
    const add = pooledGroup.getByRole('button', { name: zh ? '加账号' : 'Add accounts', exact: true })
    await page.setViewportSize({ width: zh ? 360 : 320, height: 800 })
    const account = (await activePill.boundingBox())!
    const otherAccount = (await disabledPill.boundingBox())!
    // 状态文字收进提示后，窄屏也能并排展示两个短账号，且点击区域不重叠。
    expect(account.height).toBeGreaterThanOrEqual(36)
    expect(otherAccount.height).toBeGreaterThanOrEqual(36)
    expect(otherAccount.y).toBe(account.y)
    expect(otherAccount.x).toBeGreaterThanOrEqual(account.x + account.width)
    await disabledPill.getByRole('button', { name: disabledProviderLabel }).hover()
    await expect(page.getByRole('tooltip', { name: disabledProviderLabel })).toBeVisible()
    expect((await config.boundingBox())!.y).toBe((await add.boundingBox())!.y)
    for (const lane of await page.locator('[data-slot="target-lane"]').all()) {
      expect(await lane.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
    }

    // 4. TargetDetailSheet displays disabled notice and marks disabled providers in combobox.
    await flatCard.click()
    const detailSheet = page.locator('[data-slot="target-detail-sheet"]')
    await expect(detailSheet).toBeVisible()
    await expect(detailSheet.locator('[data-slot="target-provider-disabled-notice"]')).toContainText(disabledNotice)
    const providerCombobox = detailSheet.getByRole('combobox', {
      name: zh ? '请求目标 1 的供应商' : 'Destination 1 provider',
      exact: true,
    })
    await providerCombobox.click()
    await expect(
      detailSheet.getByRole('option', { name: new RegExp(`OpenAI Codex kkyy.*${disabledStatusLabel}`) }),
    ).toBeVisible()
    await page.keyboard.press('Escape')
    await detailSheet.getByRole('button', { name: zh ? '取消' : 'Cancel', exact: true }).click()
    await expect(detailSheet).toHaveCount(0)

    // 5. GroupConfigSheet marks disabled member chip.
    await config.click()
    const groupSheet = page.locator('[data-slot="group-config-sheet"]')
    await expect(groupSheet).toBeVisible()
    const disabledMemberBtn = groupSheet.locator('button[data-provider-disabled="true"]')
    await expect(disabledMemberBtn).toContainText('Antigravity 2')
    await expect(disabledMemberBtn).toContainText(disabledProviderLabel)
    await groupSheet.getByRole('button', { name: zh ? '取消' : 'Cancel', exact: true }).click()
    await expect(groupSheet).toHaveCount(0)

    // 6. BatchAddSheet marks disabled candidate providers.
    await add.click()
    const batchSheet = page.locator('[data-slot="batch-add-sheet"]')
    await expect(batchSheet).toBeVisible()
    const candidateRow = batchSheet.locator('label').filter({ hasText: 'Antigravity 3' })
    await expect(candidateRow).toContainText(disabledStatusLabel)
    await batchSheet.getByRole('button', { name: zh ? '取消' : 'Cancel', exact: true }).click()
    await expect(batchSheet).toHaveCount(0)

    // 7. Live status refresh flips flat card back to healthy once provider is re-enabled upstream.
    flatProviderDisabled = false
    await expect(flatCard).not.toHaveAttribute('data-provider-disabled', 'true')
    await expect(flatCard.getByRole('button', { name: availableLabel })).toHaveAttribute('data-tone', 'healthy')

    // 停用区的用途冲突不应遮掉供应商禁用提示。
    await page.getByRole('combobox', { name: zh ? '用途' : 'Purpose', exact: true }).click()
    await page.getByRole('option', { name: zh ? '图片生成' : 'Image Generation', exact: true }).click()
    const dockMark = dockCard.getByRole('button', { name: new RegExp(disabledProviderLabel) })
    await expect(dockMark).toHaveAttribute('data-tone', 'error')
    await dockMark.hover()
    const hint = page.getByRole('tooltip').filter({ hasText: disabledProviderLabel })
    await expect(hint).toContainText(zh ? '请求目标不支持此用途' : 'Destination does not support this purpose')
  })
}
