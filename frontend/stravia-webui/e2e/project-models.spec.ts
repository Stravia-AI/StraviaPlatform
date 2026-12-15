import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test('compact model cards keep tiered prices and peak windows accessible on narrow screens', async ({ page }) => {
  await prepareApp(page)
  const project = { id: 'studio', name: 'Studio', is_enabled: true, allow_all_models: true, model_ids: [] }
  const models = ['gpt-6.3-astra', 'fast', 'design', 'private/' + 'model-'.repeat(12)].map((model_id) => ({
    id: model_id,
    model_id,
    purpose: 'inference',
    modalities: { input: ['text', 'image', 'audio'], output: ['text'] },
    context_window: 272000,
    billing: {
      mode: 'per_token',
      price: {
        input: '2.15',
        context_over_200k: { output: '13.5' },
        peak: {
          multiplier: '1.5',
          weekdays: [1],
          timezone: 'Asia/Shanghai',
          ranges: [{ start: '09:00', end: '18:00' }],
        },
      },
    },
  }))
  await page.route('**/api/v1/projects/studio', (route) => route.fulfill({ json: { data: project } }))
  await page.route('**/api/v1/projects/studio/models', (route) => route.fulfill({ json: { data: models } }))
  await page.setViewportSize({ width: 1440, height: 850 })
  await page.goto('/projects/studio/models')
  const cards = page.getByRole('article')
  await expect(cards).toHaveCount(4)
  const tops = await cards.evaluateAll((items) => items.map((item) => item.getBoundingClientRect().top))
  expect(tops[2]).toBe(tops[0])
  await page.setViewportSize({ width: 320, height: 640 })
  expect(await cards.evaluateAll((items) => items.every((item) => item.scrollWidth <= item.clientWidth))).toBe(true)
  const trigger = cards.first().getByRole('button', { name: 'Per token' })
  await trigger.click()
  const prices = page.getByRole('dialog', { name: 'Usage price' })
  await expect(prices).toBeInViewport({ ratio: 1 })
  await expect(prices).toContainText('Price per million tokens')
  await expect(prices).toContainText('$2.15')
  await expect(prices).toContainText('$13.5')
  await expect(prices).toContainText('×1.5')
  await expect(prices).toContainText('09:00–18:00 (Asia/Shanghai)')
  await page.keyboard.press('Escape')
  await expect(trigger).toBeFocused()
})

test('a project directory that finishes after currency still replaces the loading state', async ({ page }) => {
  await prepareApp(page)
  const project = { id: 'studio', name: 'Studio', is_enabled: true, allow_all_models: false, model_ids: ['atlas'] }
  const models = Promise.withResolvers<void>()
  await page.route('**/api/v1/projects/studio', (route) => route.fulfill({ json: { data: project } }))
  await page.route('**/api/v1/projects/studio/models', async (route) => {
    await models.promise
    await route.fulfill({
      json: { data: [{ id: 'atlas', model_id: 'atlas', display_name: 'Native atlas', purpose: 'inference' }] },
    })
  })
  const currency = page.waitForResponse('**/api/v1/currency')
  await page.goto('/projects/studio/models')
  try {
    await (await currency).finished()
    await expect(page.getByRole('heading', { name: 'Available models' })).toBeVisible()
  } finally {
    models.resolve()
  }
  await expect(page.getByRole('article', { name: 'Native atlas' })).toContainText('atlas')
})

test('project directory searches only eligible models and clears the previous project', async ({ page }) => {
  await prepareApp(page)
  const globalReads: string[] = []
  page.on('request', (request) => {
    if (/\/api\/v1\/(models|routes|api-keys)(\?|$)/.test(request.url())) globalReads.push(request.url())
  })
  const model = {
    id: 'alpha-route',
    model_id: 'alpha-17',
    display_name: 'Morning light',
    purpose: 'inference',
    context_window: 128000,
    modalities: { input: ['text', 'image'], output: ['text'] },
    billing: { mode: 'per_call', amount: '0.23', currency: 'usd' },
  }
  const directories = {
    alpha: [model, { ...model, id: 'late', model_id: 'evening-21', display_name: 'Twilight' }],
    beta: [
      {
        ...model,
        id: 'beta-route',
        model_id: 'beta-31',
        display_name: 'Noon',
        context_window: null,
        billing: null,
        modalities: null,
      },
    ],
    empty: [],
  }
  for (const [id, models] of Object.entries(directories)) {
    const project = {
      id,
      name: id,
      is_enabled: true,
      allow_all_models: false,
      model_ids: models.map((model) => model.id),
    }
    await page.route('**/api/v1/projects/' + id, (route) => route.fulfill({ json: { data: project } }))
    await page.route('**/api/v1/projects/' + id + '/models', (route) => route.fulfill({ json: { data: models } }))
  }
  await page.goto('/projects/alpha/models')
  const search = page.getByRole('searchbox')
  await expect(page.getByText('Twilight')).toBeVisible()
  await search.fill('MORNING')
  await expect(page.getByText('Twilight')).toHaveCount(0)
  const entry = page.getByRole('article', { name: 'Morning light' })
  await expect(entry).toContainText('alpha-17')
  await expect(entry).toContainText('128,000')
  await expect(entry).toContainText('Image')
  await expect(entry).toContainText('$0.23')
  await search.fill('beta-31')
  await expect(page.getByText('No models match your search.')).toBeVisible()
  await page.goto('/projects/beta/models')
  await expect(search).toHaveValue('')
  await expect(page.getByRole('article', { name: 'Noon' })).toContainText('Not billed')
  await search.fill('alpha-17')
  await expect(page.getByText('No models match your search.')).toBeVisible()
  await page.goto('/projects/empty/models')
  await expect(page.getByText('No models are available for this project.')).toBeVisible()
  expect(globalReads).toEqual([])
})
