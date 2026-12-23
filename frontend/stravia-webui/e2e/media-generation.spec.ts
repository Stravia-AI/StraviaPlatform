import { expect, test } from '@playwright/test'

import { prepareApp, routePage } from './prepare-app'

interface GroupedConfig {
  image: { enabled: boolean }
  speech: { enabled: boolean }
}

const missingValidation = { valid: false, code: 'media_generation_no_eligible_routes', message: null }
const validValidation = { valid: true, code: null, message: null }

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

test('available models are read-only and concurrent enabled changes preserve both capabilities', async ({ page }) => {
  let config: GroupedConfig = { image: { enabled: false }, speech: { enabled: false } }
  const writes: GroupedConfig[] = []
  const { promise: firstWriteReady, resolve: releaseFirst } = Promise.withResolvers<void>()
  let rejectNext = false
  await page.route('**/api/v1/media-generation/config', async (route) => {
    if (route.request().method() === 'PUT') {
      const next = route.request().postDataJSON() as GroupedConfig & { revision: number }
      writes.push(next)
      if (writes.length === 1) await firstWriteReady
      if (rejectNext) {
        rejectNext = false
        await route.fulfill({ status: 503, json: { code: 'media_generation_config_unavailable' } })
        return
      }
      config = { image: next.image, speech: next.speech }
    }
    await route.fulfill({
      json: { data: { revision: 1, config, validation: { image: validValidation, speech: validValidation } } },
    })
  })
  await page.route('**/api/v1/media-generation/eligible-routes*', (route) => {
    const kind = new URL(route.request().url()).searchParams.get('kind')
    return route.fulfill({
      json: {
        data:
          kind === 'image'
            ? [
                { id: 'exact-image-route-a', name: 'Image Model A' },
                { id: 'exact-image-route-b', name: 'Image Model B' },
              ]
            : [{ id: 'exact-speech-route', name: 'Speech Model' }],
      },
    })
  })
  await page.goto('/media-generation')
  const image = page.locator('#media-generation-image')
  const speech = page.locator('#media-generation-speech')
  await expect(image.getByRole('list', { name: 'Available image models' })).toBeVisible()
  await expect(image.getByText('Image Model A', { exact: true })).toBeVisible()
  await expect(image.getByText('exact-image-route-a', { exact: true })).toBeVisible()
  await expect(image.getByText('Image Model B', { exact: true })).toBeVisible()
  await expect(speech.getByText('Speech Model', { exact: true })).toBeVisible()
  await expect(speech.getByText('exact-speech-route', { exact: true })).toBeVisible()
  await expect(image.getByRole('combobox')).toHaveCount(0)
  await expect(page.getByRole('button', { name: /Unlink/ })).toHaveCount(0)

  const imageSwitch = image.getByRole('switch', { name: 'Enable image generation' })
  const speechSwitch = speech.getByRole('switch', { name: 'Enable speech synthesis' })
  await expect(imageSwitch).toBeEnabled()
  await expect(speechSwitch).toBeEnabled()
  await imageSwitch.click()
  await expect(imageSwitch).toBeDisabled()
  await speechSwitch.click()
  await expect(speechSwitch).toBeDisabled()
  releaseFirst()
  await expect(imageSwitch).toBeChecked()
  await expect(speechSwitch).toBeChecked()
  await expect
    .poll(() => writes)
    .toEqual([
      { revision: 1, image: { enabled: true }, speech: { enabled: false } },
      { revision: 1, image: { enabled: true }, speech: { enabled: true } },
    ])

  rejectNext = true
  await expect(imageSwitch).toBeEnabled()
  await imageSwitch.click()
  await expect(image.getByRole('alert')).toContainText('configuration is unavailable')
  await expect(imageSwitch).toBeChecked()
  await expect(imageSwitch).toBeEnabled()
  await imageSwitch.click()
  await expect(imageSwitch).not.toBeChecked()
  await expect(speechSwitch).toBeChecked()
  expect(config).toEqual({ image: { enabled: false }, speech: { enabled: true } })
  await expect(image.getByRole('alert')).toHaveCount(0)
})

test('enabling an eligible model refreshes the cached media validation when returning from Models', async ({
  page,
}) => {
  // Keep cached data younger than its stale time throughout the cross-page operation.
  await page.clock.setFixedTime(new Date('2026-12-11T12:00:00Z'))
  let modelEnabled = false
  const model = {
    id: 'restored-image-route',
    model_id: 'restored-image-route',
    display_name: 'Restored image model',
    purpose: 'image_generation',
    balance: 'traffic_equalization',
    web_search_bound: false,
    target_provider: 'image-provider',
    target_model: 'upstream-image-model',
    supported_thinking_levels: [],
    targets: [
      {
        id: 'image-target',
        backend_kind: 'provider',
        provider_id: 'image-provider',
        model_id: 'restored-image-route',
        model: 'upstream-image-model',
        enabled: true,
        purpose_mismatch: false,
        route_purposes: ['image_generation'],
        priority: 1,
        thinking_level_map: [],
      },
    ],
  }
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: {
        data: routePage([
          {
            id: 'image-provider',
            name: 'Image provider',
            vendor: 'openai-compatible',
            protocol: 'openai-compatible',
            is_enabled: true,
          },
        ]),
      },
    }),
  )
  await page.route('**/api/v1/models', (route) =>
    route.fulfill({ json: { data: routePage([{ ...model, is_enabled: modelEnabled }]) } }),
  )
  await page.route('**/api/v1/models/restored-image-route', async (route) => {
    if (route.request().method() === 'PATCH') modelEnabled = route.request().postDataJSON().is_enabled
    await route.fulfill({ json: { data: { ...model, is_enabled: modelEnabled } } })
  })
  await page.route('**/api/v1/media-generation/config', (route) =>
    route.fulfill({
      json: {
        data: {
          revision: 1,
          config: { image: { enabled: false }, speech: { enabled: false } },
          validation: { image: modelEnabled ? validValidation : missingValidation, speech: missingValidation },
        },
      },
    }),
  )
  await page.route('**/api/v1/media-generation/eligible-routes*', (route) => {
    const image = new URL(route.request().url()).searchParams.get('kind') === 'image'
    return route.fulfill({ json: { data: image && modelEnabled ? [{ id: model.id, name: model.display_name }] : [] } })
  })

  await page.goto('/media-generation')
  const image = page.locator('#media-generation-image')
  const imageSwitch = image.getByRole('switch', { name: 'Enable image generation' })
  await expect(imageSwitch).toBeDisabled()
  await expect(imageSwitch).toHaveAccessibleDescription(/Add an eligible image model before enabling/)
  await page.getByRole('link', { name: 'Models', exact: true }).click()
  const modelRow = page.getByRole('row').filter({ hasText: 'Restored image model' })
  await expect(modelRow).toContainText('Disabled')
  const moreActions = page.getByRole('button', { name: 'More actions for Restored image model', exact: true })
  await moreActions.click()
  await page.getByRole('menuitem', { name: 'Enable model', exact: true }).click()
  await expect(modelRow).not.toContainText('Disabled')
  await moreActions.click()
  const disableItem = page.getByRole('menuitem', { name: 'Disable model', exact: true })
  await expect(disableItem).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(disableItem).toBeHidden()
  expect(modelEnabled).toBe(true)
  await page
    .getByRole('navigation', { name: 'Primary navigation' })
    .getByRole('link', { name: 'Global defaults' })
    .click()
  await page.getByRole('main').locator('a[href="/admin/media-generation"]').click()
  await expect(image.getByText('restored-image-route', { exact: true })).toBeVisible()
  await expect(imageSwitch).toBeEnabled()
  await expect(imageSwitch).toHaveAccessibleDescription('')
})

test('configuration and candidate failures do not expose upstream diagnostics', async ({ page }) => {
  await page.route('**/api/v1/media-generation/config', (route) =>
    route.fulfill({ status: 400, json: { code: 'invalid_input', message: 'private configuration detail' } }),
  )
  await page.goto('/media-generation')
  await expect(page.getByRole('alert')).toContainText('The request failed.')
  await expect(page.locator('body')).not.toContainText('private configuration detail')
  await page.unroute('**/api/v1/media-generation/config')
  await page.route('**/api/v1/media-generation/eligible-routes*', (route) =>
    route.fulfill({ status: 400, json: { code: 'WEB_PROVIDER_UNAVAILABLE', message: 'private provider detail' } }),
  )
  await page.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(page.locator('#media-generation-image')).toContainText('The request failed.')
  await expect(page.locator('body')).not.toContainText('private provider detail')
})

test('loading and failed candidates stay unavailable until a successful retry', async ({ page }) => {
  const { promise: candidatesReady, resolve: releaseCandidates } = Promise.withResolvers<void>()
  let fail = true
  await page.route('**/api/v1/media-generation/config', (route) =>
    route.fulfill({
      json: {
        data: {
          revision: 1,
          config: { image: { enabled: false }, speech: { enabled: true } },
          validation: { image: validValidation, speech: missingValidation },
        },
      },
    }),
  )
  await page.route('**/api/v1/media-generation/eligible-routes*', async (route) => {
    if (new URL(route.request().url()).searchParams.get('kind') === 'speech') {
      await route.fulfill({ json: { data: [] } })
      return
    }
    await candidatesReady
    await route.fulfill(
      fail
        ? { status: 503, json: { code: 'media_generation_config_unavailable' } }
        : { json: { data: [{ id: 'recovered-route', name: 'Recovered image model' }] } },
    )
  })
  await page.goto('/media-generation')
  const image = page.locator('#media-generation-image')
  const imageSwitch = image.getByRole('switch', { name: 'Enable image generation' })
  await expect(imageSwitch).toBeDisabled()
  await expect(imageSwitch).toHaveAccessibleDescription('Loading available models')
  // A saved enabled state can still be turned off after all candidates disappear.
  await expect(page.getByRole('switch', { name: 'Enable speech synthesis' })).toBeEnabled()
  releaseCandidates()
  await expect(image.getByText('Available image models could not be loaded.')).toBeVisible()
  await expect(imageSwitch).toHaveAccessibleDescription(/Available image models could not be loaded\./)
  await expect(imageSwitch).toBeDisabled()
  await expect(image.getByRole('list')).toHaveCount(0)
  fail = false
  await image.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(image.getByText('recovered-route', { exact: true })).toBeVisible()
  await expect(imageSwitch).toBeEnabled()
  await expect(imageSwitch).toHaveAccessibleDescription('')
})

test('empty media generation configuration stays usable in Chinese dark mode at 320px', async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem('stravia-locale', 'zh-CN')
    localStorage.setItem('stravia-theme', 'system')
  })
  await page.emulateMedia({ colorScheme: 'dark' })
  await page.setViewportSize({ width: 320, height: 760 })
  await page.route('**/api/v1/media-generation/config', (route) =>
    route.fulfill({
      json: {
        data: {
          revision: 1,
          config: { image: { enabled: false }, speech: { enabled: false } },
          validation: { image: missingValidation, speech: missingValidation },
        },
      },
    }),
  )
  await page.route('**/api/v1/media-generation/eligible-routes*', (route) => route.fulfill({ json: { data: [] } }))
  await page.goto('/media-generation')
  await expect(page.locator('html')).toHaveClass(/\bdark\b/)
  await expect(page.getByRole('heading', { level: 1, name: '媒体生成', exact: true })).toBeVisible()
  const imageSwitch = page.getByRole('switch', { name: '启用图片生成' })
  const speechSwitch = page.getByRole('switch', { name: '启用语音合成' })
  await expect(imageSwitch).toBeDisabled()
  await expect(speechSwitch).toBeDisabled()
  await expect(imageSwitch).toHaveAccessibleDescription(/启用图片生成前，请先添加符合条件的图片模型/)
  await expect(speechSwitch).toHaveAccessibleDescription(/启用语音合成前，请先添加符合条件的语音模型/)
  const addModelLinks = page.getByRole('link', { name: '添加模型' })
  await expect(addModelLinks).toHaveCount(2)
  await expect(addModelLinks.nth(0)).toHaveAttribute('href', '/admin/models/new')
  await expect(addModelLinks.nth(1)).toHaveAttribute('href', '/admin/models/new')
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

for (const width of [2560, 390]) {
  test(`media settings column stays centered and model IDs remain copyable at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 900 })
    await page.route('**/api/v1/media-generation/config', (route) =>
      route.fulfill({
        json: {
          data: {
            revision: 1,
            config: { image: { enabled: false }, speech: { enabled: false } },
            validation: { image: validValidation, speech: validValidation },
          },
        },
      }),
    )
    await page.route('**/api/v1/media-generation/eligible-routes*', (route) => {
      const kind = new URL(route.request().url()).searchParams.get('kind')
      return route.fulfill({
        json: { data: [{ id: `${kind}-model-with-an-exact-long-model-id`, name: `${kind} model` }] },
      })
    })
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write'])
    await page.goto('/media-generation')
    const title = page.getByRole('heading', { level: 1, name: 'Media generation', exact: true })
    await expect(title).toBeVisible()
    const imageList = page.getByRole('list', { name: 'Available image models' })
    await imageList.getByRole('button', { name: /Copy/ }).click()
    await expect
      .poll(() => page.evaluate(() => navigator.clipboard.readText()))
      .toBe('image-model-with-an-exact-long-model-id')
    const section = (await page.locator('[data-slot="settings-section-panel"]').first().boundingBox())!
    expect(section.width).toBeLessThanOrEqual(48 * 16 + 1)
    const route = (await page.locator('.route-page').boundingBox())!
    expect(Math.abs(section.x - route.x - (route.x + route.width - section.x - section.width))).toBeLessThan(2)
    expect(Math.abs(section.x - (await title.boundingBox())!.x)).toBeLessThan(2)
    await expect(page.getByRole('button', { name: 'Save settings', exact: true })).toHaveCount(0)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}
