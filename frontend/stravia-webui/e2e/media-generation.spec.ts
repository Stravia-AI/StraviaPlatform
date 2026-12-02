import { expect, test } from '@playwright/test'

import { prepareApp } from './prepare-app'

interface GroupedConfig {
  image: { enabled: boolean; route_id: string | null }
  speech: { enabled: boolean; route_id: string | null }
}

const missingValidation = { valid: false, code: 'media_generation_route_missing', message: null }
const validValidation = { valid: true, code: null, message: null }

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

for (const enabled of [false, true]) {
  test(`saving no image route releases a previously opened model (image enabled: ${enabled})`, async ({ page }) => {
    let config: GroupedConfig = {
      image: { enabled, route_id: 'historical-image-route' },
      speech: { enabled: false, route_id: null },
    }
    const model = {
      id: 'historical-image-route',
      model_id: 'historical-image-route',
      display_name: 'Historical image route',
      balance: 'traffic_equalization',
      purpose: null,
      image_generation_bound: true,
      speech_generation_bound: false,
      web_search_bound: false,
      is_enabled: true,
      supported_thinking_levels: [],
      targets: [
        {
          id: 'historical-target',
          provider_id: 'text-provider',
          model: 'text-model',
          enabled: true,
          priority: 0,
          first_token_timeout_ms: 60000,
          target_retry_budget: 0,
          target_cooldown_ms: 60000,
          thinking_level_map: [],
          route_purposes: ['inference'],
          purpose_mismatch: true,
        },
      ],
    }
    let savedPurpose: string | undefined
    let modelReads = 0
    const { promise: modelRefresh, resolve: releaseModelRefresh } = Promise.withResolvers<void>()
    await page.route('**/api/v1/providers', (route) =>
      route.fulfill({
        json: {
          data: [{ id: 'text-provider', name: 'Text service', protocol: 'openai-compatible', is_enabled: true }],
        },
      }),
    )
    await page.route('**/api/v1/providers/text-provider/models', (route) =>
      route.fulfill({
        json: {
          data: { models: [{ id: 'text-model', name: 'Text model', available: true, route_purposes: ['inference'] }] },
        },
      }),
    )
    await page.route('**/api/v1/models', (route) =>
      route.fulfill({
        json: { data: [{ ...model, image_generation_bound: config.image.route_id === model.model_id }] },
      }),
    )
    await page.route('**/api/v1/models/historical-image-route', async (route) => {
      if (route.request().method() === 'GET') {
        if (++modelReads > 1) await modelRefresh
      } else {
        const input = route.request().postDataJSON()
        if (config.image.route_id) {
          await route.fulfill({
            status: 409,
            json: {
              code: 'resource_in_use',
              error: 'Route is still referenced by media generation',
              params: {
                blockers: [
                  {
                    kind: 'media_generation',
                    id: 'image',
                    label: 'Media Generation',
                    detail: 'Image route',
                  },
                ],
              },
            },
          })
          return
        }
        savedPurpose = input.purpose
      }
      await route.fulfill({
        json: { data: { ...model, image_generation_bound: config.image.route_id === model.model_id } },
      })
    })
    await page.route('**/api/v1/models/historical-image-route/target-statuses', (route) =>
      route.fulfill({ json: { data: [] } }),
    )
    await page.route('**/api/v1/media-generation/config', async (route) => {
      if (route.request().method() === 'PUT') config = route.request().postDataJSON()
      await route.fulfill({
        json: {
          data: {
            config,
            validation: {
              image: {
                valid: false,
                code: config.image.route_id ? 'route_purpose_unconfigured' : 'media_generation_route_missing',
                message: null,
              },
              speech: missingValidation,
            },
          },
        },
      })
    })
    await page.route('**/api/v1/media-generation/eligible-routes*', (route) => route.fulfill({ json: { data: [] } }))

    await page.goto('/models/historical-image-route')
    await page.getByRole('combobox', { name: 'Purpose', exact: true }).click()
    await page.getByRole('option', { name: 'Inference', exact: true }).click()
    await page.getByRole('link', { name: 'Open media generation', exact: true }).click()
    await page.getByRole('button', { name: 'Discard changes', exact: true }).click()
    await expect(page.getByRole('combobox', { name: 'Image route', exact: true })).toHaveValue('historical-image-route')

    const sheet = page.locator('[data-slot="sheet-content"]')
    await page.getByRole('button', { name: 'Unlink image route', exact: true }).click()
    await expect(sheet.getByText('Unlinking the image route also turns off image generation.')).toBeVisible()
    await sheet.getByRole('button', { name: 'Cancel', exact: true }).click()
    await expect(sheet).toHaveCount(0)
    expect(config).toEqual({
      image: { enabled, route_id: 'historical-image-route' },
      speech: { enabled: false, route_id: null },
    })
    await page.getByRole('button', { name: 'Unlink image route', exact: true }).click()
    await sheet.getByRole('button', { name: 'Unlink route', exact: true }).click()
    await expect
      .poll(() => config)
      .toEqual({ image: { enabled: false, route_id: null }, speech: { enabled: false, route_id: null } })
    await expect(sheet).toHaveCount(0)
    await expect(page.getByRole('switch', { name: 'Enable image generation' })).not.toBeChecked()

    await page
      .getByRole('navigation', { name: 'Primary navigation' })
      .getByRole('link', { name: 'Models', exact: true })
      .click()
    await page.getByRole('row').filter({ hasText: 'Historical image route' }).click()
    await page.getByRole('combobox', { name: 'Purpose', exact: true }).click()
    await page.getByRole('option', { name: 'Inference', exact: true }).click()
    await page.getByRole('textbox', { name: 'Display name', exact: true }).fill('Recovered draft')
    releaseModelRefresh()
    await expect(page.getByRole('link', { name: 'Open media generation', exact: true })).toHaveCount(0)
    await expect(page.getByRole('textbox', { name: 'Display name', exact: true })).toHaveValue('Recovered draft')
    await expect(page.getByRole('combobox', { name: 'Purpose', exact: true })).toHaveText('Inference')
    await page.getByRole('button', { name: 'Save model', exact: true }).click()
    await expect.poll(() => savedPurpose).toBe('inference')
  })
}

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`invalid saved route can be disabled and unlinked independently (${locale}, 320px)`, async ({ page }) => {
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 320, height: 780 })
    const zh = locale === 'zh-CN'
    let config: GroupedConfig = {
      image: { enabled: true, route_id: 'historical-image-route' },
      speech: { enabled: true, route_id: 'speech-ok' },
    }
    const writes: GroupedConfig[] = []
    await page.route('**/api/v1/media-generation/config', async (route) => {
      if (route.request().method() === 'PUT') {
        config = route.request().postDataJSON()
        writes.push(structuredClone(config))
      }
      await route.fulfill({
        json: {
          data: {
            config,
            validation: {
              image: {
                valid: false,
                code: config.image.route_id ? 'route_purpose_unconfigured' : 'media_generation_route_missing',
                message: 'Route requires reconfiguration.',
              },
              speech: validValidation,
            },
          },
        },
      })
    })
    await page.route('**/api/v1/media-generation/eligible-routes*', (route) => {
      const kind = new URL(route.request().url()).searchParams.get('kind')
      return route.fulfill({ json: { data: kind === 'speech' ? [{ id: 'speech-ok', name: 'Speech OK' }] : [] } })
    })
    await page.goto('/media-generation')
    await expect(page.getByRole('combobox', { name: zh ? '图片路由' : 'Image route', exact: true })).toHaveValue(
      'historical-image-route',
    )
    const imageSection = page.locator('#media-generation-image')
    const speechSection = page.locator('#media-generation-speech')
    await expect(imageSection.getByRole('alert')).toBeVisible()
    await expect(speechSection.getByRole('alert')).toHaveCount(0)

    await imageSection.getByRole('switch', { name: zh ? '启用图片生成' : 'Enable image generation' }).click()
    await expect.poll(() => writes.length).toBe(1)
    expect(writes[0]).toEqual({
      image: { enabled: false, route_id: 'historical-image-route' },
      speech: { enabled: true, route_id: 'speech-ok' },
    })

    await imageSection.getByRole('button', { name: zh ? '解除图片路由' : 'Unlink image route', exact: true }).click()
    const sheet = page.locator('[data-slot="sheet-content"]')
    await expect(sheet).toBeVisible()
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
    expect(writes).toHaveLength(1)
    await sheet.getByRole('button', { name: zh ? '解除路由' : 'Unlink route', exact: true }).click()
    await expect.poll(() => writes.length).toBe(2)
    expect(writes[1]).toEqual({
      image: { enabled: false, route_id: null },
      speech: { enabled: true, route_id: 'speech-ok' },
    })
    await expect(
      speechSection.getByRole('switch', { name: zh ? '启用语音合成' : 'Enable speech synthesis' }),
    ).toBeChecked()
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}

test('image and speech sections save routes and toggles independently and recover from rejected routes', async ({
  page,
}) => {
  let config: GroupedConfig = {
    image: { enabled: false, route_id: 'img-a' },
    speech: { enabled: false, route_id: null },
  }
  const writes: GroupedConfig[] = []
  let rejectImageBOnce = true

  await page.route('**/api/v1/media-generation/config', async (route) => {
    if (route.request().method() === 'GET') {
      await route.fulfill({
        json: {
          data: {
            config,
            validation: {
              image: config.image.route_id ? validValidation : missingValidation,
              speech: config.speech.route_id ? validValidation : missingValidation,
            },
          },
        },
      })
      return
    }

    const input = route.request().postDataJSON() as GroupedConfig
    writes.push(structuredClone(input))
    if (input.image.route_id === 'img-b' && rejectImageBOnce) {
      rejectImageBOnce = false
      await route.fulfill({
        status: 400,
        json: {
          error: 'The selected route contains an incompatible destination.',
          code: 'media_generation_target_incompatible',
        },
      })
      return
    }

    config = input
    await route.fulfill({
      json: {
        data: {
          config,
          validation: {
            image: config.image.route_id ? validValidation : missingValidation,
            speech: config.speech.route_id ? validValidation : missingValidation,
          },
        },
      },
    })
  })
  await page.route('**/api/v1/media-generation/eligible-routes*', async (route) => {
    const kind = new URL(route.request().url()).searchParams.get('kind')
    await route.fulfill({
      json: {
        data:
          kind === 'speech'
            ? [
                { id: 'tts-a', name: 'Speech Route A' },
                { id: 'tts-b', name: 'Speech Route B' },
              ]
            : [
                { id: 'img-a', name: 'Image Route A' },
                { id: 'img-b', name: 'Image Route B' },
              ],
      },
    })
  })

  await page.goto('/media-generation')
  await expect(page.getByRole('heading', { level: 1, name: 'Media generation', exact: true })).toBeVisible()
  await expect(page.getByRole('heading', { level: 2, name: 'Image generation', exact: true })).toBeVisible()
  await expect(page.getByRole('heading', { level: 2, name: 'Speech synthesis', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Save settings', exact: true })).toHaveCount(0)

  // Rejected image route reverts to server value and shows image-specific error.
  const imageSelect = page.getByRole('combobox', { name: 'Image route', exact: true })
  await imageSelect.click()
  await page.getByRole('option', { name: /Image Route B/ }).click()
  await expect(page.getByText(/not compatible with image generation/i)).toBeVisible()
  await expect(imageSelect).toHaveValue('Image Route A')
  await expect(page.getByText('Media generation settings saved.')).toHaveCount(0)

  // Speech route selection and independent enable work without mutating image config.
  const speechSwitch = page.getByRole('switch', { name: 'Enable speech synthesis' })
  await expect(speechSwitch).toBeDisabled()
  const speechSelect = page.getByRole('combobox', { name: 'Speech route', exact: true })
  await speechSelect.click()
  await page.getByRole('option', { name: /Speech Route A/ }).click()
  await expect(speechSelect).toHaveValue('Speech Route A')
  await expect(speechSwitch).toBeEnabled()
  await speechSwitch.click()
  await expect(speechSwitch).toBeChecked()
  await expect(page.getByRole('switch', { name: 'Enable image generation' })).not.toBeChecked()
  expect(config).toEqual({ image: { enabled: false, route_id: 'img-a' }, speech: { enabled: true, route_id: 'tts-a' } })

  // Image toggle and route retry preserve speech config.
  await page.getByRole('switch', { name: 'Enable image generation' }).click()
  await expect(page.getByRole('switch', { name: 'Enable image generation' })).toBeChecked()
  await imageSelect.click()
  await page.getByRole('option', { name: /Image Route B/ }).click()
  await expect
    .poll(() => config)
    .toEqual({ image: { enabled: true, route_id: 'img-b' }, speech: { enabled: true, route_id: 'tts-a' } })
  await expect(imageSelect).toHaveValue('Image Route B')
  await expect(page.getByText(/not compatible with image generation/i)).toHaveCount(0)
})

test('media generation unlink Sheet locks submit, cancel and close while saving', async ({ page }) => {
  const { promise: gate, resolve: release } = Promise.withResolvers<void>()
  let config: GroupedConfig = {
    image: { enabled: true, route_id: 'img-a' },
    speech: { enabled: true, route_id: 'tts-a' },
  }
  await page.route('**/api/v1/media-generation/config', async (route) => {
    if (route.request().method() === 'PUT') {
      await gate
      config = route.request().postDataJSON()
    }
    await route.fulfill({
      json: {
        data: {
          config,
          validation: {
            image: config.image.route_id ? validValidation : missingValidation,
            speech: config.speech.route_id ? validValidation : missingValidation,
          },
        },
      },
    })
  })
  await page.route('**/api/v1/media-generation/eligible-routes*', (route) => {
    const kind = new URL(route.request().url()).searchParams.get('kind')
    return route.fulfill({
      json: {
        data: kind === 'speech' ? [{ id: 'tts-a', name: 'Speech Route A' }] : [{ id: 'img-a', name: 'Image Route A' }],
      },
    })
  })
  await page.goto('/media-generation')
  await page.getByRole('button', { name: 'Unlink speech route', exact: true }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  const submit = sheet.getByRole('button', { name: /Unlink route/ })
  await submit.click()
  await expect(submit).toBeDisabled()
  await expect(submit).toHaveAttribute('aria-busy', 'true')
  await expect(sheet.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
  await expect(sheet.getByRole('button', { name: 'Close', exact: true })).toBeDisabled()
  await page.keyboard.press('Escape')
  await expect(sheet).toBeVisible()
  release()
  await expect(sheet).toHaveCount(0)
  await expect
    .poll(() => config)
    .toEqual({ image: { enabled: true, route_id: 'img-a' }, speech: { enabled: false, route_id: null } })
})

test('empty media generation configuration stays usable in Chinese dark mode at 320px', async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem('stravia-locale', 'zh-CN')
    localStorage.setItem('stravia-theme', 'system')
  })
  await page.emulateMedia({ colorScheme: 'dark' })
  await page.setViewportSize({ width: 320, height: 760 })
  await page.route('**/api/v1/media-generation/config', async (route) => {
    await route.fulfill({
      json: {
        data: {
          config: { image: { enabled: false, route_id: null }, speech: { enabled: false, route_id: null } },
          validation: { image: missingValidation, speech: missingValidation },
        },
      },
    })
  })
  await page.route('**/api/v1/media-generation/eligible-routes*', async (route) => {
    await route.fulfill({ json: { data: [] } })
  })

  await page.goto('/media-generation')

  await expect(page.locator('html')).toHaveClass(/\bdark\b/)
  await expect(page.getByRole('heading', { level: 1, name: '媒体生成', exact: true })).toBeVisible()
  await expect(page.getByRole('heading', { level: 2, name: '图片生成', exact: true })).toBeVisible()
  await expect(page.getByRole('heading', { level: 2, name: '语音合成', exact: true })).toBeVisible()

  const imageSwitch = page.getByRole('switch', { name: '启用图片生成' })
  const speechSwitch = page.getByRole('switch', { name: '启用语音合成' })
  await expect(imageSwitch).toBeDisabled()
  await expect(speechSwitch).toBeDisabled()
  await expect(imageSwitch).toHaveAccessibleDescription(/请先选择并保存图片路由/)
  await expect(speechSwitch).toHaveAccessibleDescription(/请先选择并保存语音路由/)

  const addModelLinks = page.getByRole('link', { name: '添加模型' })
  await expect(addModelLinks).toHaveCount(2)
  await expect(addModelLinks.nth(0)).toHaveAttribute('href', '/models/new')
  await expect(addModelLinks.nth(1)).toHaveAttribute('href', '/models/new')
  await expect(page.getByRole('button', { name: '保存设置' })).toHaveCount(0)
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

for (const width of [2560, 390]) {
  test(`media settings column stays within 48rem, centered and aligned with the title at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 900 })
    await page.route('**/api/v1/media-generation/config', (route) =>
      route.fulfill({
        json: {
          data: {
            config: { image: { enabled: false, route_id: 'image' }, speech: { enabled: false, route_id: 'speech' } },
            validation: { image: validValidation, speech: validValidation },
          },
        },
      }),
    )
    await page.route('**/api/v1/media-generation/eligible-routes*', (route) => {
      const kind = new URL(route.request().url()).searchParams.get('kind')
      return route.fulfill({
        json: {
          data: kind === 'speech' ? [{ id: 'speech', name: 'Speech model' }] : [{ id: 'image', name: 'Image model' }],
        },
      })
    })
    await page.goto('/media-generation')
    const title = page.getByRole('heading', { level: 1, name: 'Media generation', exact: true })
    await expect(title).toBeVisible()
    await expect(page.getByRole('switch', { name: 'Enable image generation' })).toBeVisible()
    await expect(page.getByRole('switch', { name: 'Enable speech synthesis' })).toBeVisible()
    const section = (await page.locator('[data-slot="settings-section-panel"]').first().boundingBox())!
    expect(section.width).toBeLessThanOrEqual(48 * 16 + 1)
    const route = (await page.locator('.route-page').boundingBox())!
    expect(Math.abs(section.x - route.x - (route.x + route.width - section.x - section.width))).toBeLessThan(2)
    expect(Math.abs(section.x - (await title.boundingBox())!.x)).toBeLessThan(2)
    expect(await page.locator('header').filter({ has: title }).getByRole('switch').count()).toBe(0)
    await expect(page.getByRole('button', { name: 'Save settings', exact: true })).toHaveCount(0)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}
