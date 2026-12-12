import { expect, test, type Page } from '@playwright/test'

import { prepareApp } from './prepare-app'

const modelId = '4d93a8ac-0d1f-4891-8780-55c2f566c084'
const secondModelId = 'd414f418-547e-4269-b917-fec9a10c39bb'
const modelName = 'gpt-5.6-sol'
const secondModelName = 'gpt-5.6-luna'

const project = {
  id: 'team',
  name: 'Team',
  description: '',
  is_default: false,
  is_enabled: true,
  rpm_limit: null,
  allow_all_models: true,
  model_ids: [] as string[],
  feature_overrides: {},
  api_key_count: 0,
  created_at: '2026-08-17T00:00:00Z',
  updated_at: '2026-08-17T00:00:00Z',
}

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.route('**/api/v1/projects/team', (route) => route.fulfill({ json: { data: project } }))
})

async function openModelAccess(page: Page, initial = project) {
  await page.route('**/api/v1/projects/team/effective-config', (route) => route.fulfill({ json: { data: effective } }))
  let stored = initial
  const updates: Record<string, unknown>[] = []
  await page.route('**/api/v1/projects/team', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON()
      updates.push(input)
      stored = { ...stored, ...input, updated_at: new Date(Date.parse(stored.updated_at) + 1000).toISOString() }
    }
    await route.fulfill({ json: { data: stored } })
  })
  await page.route('**/api/v1/models', async (route) => {
    await route.fulfill({
      json: {
        data: [
          {
            id: modelId,
            model_id: modelName,
            display_name: 'GPT 5.6 Sol',
            balance: 'weighted',
            is_enabled: true,
            created_at: '2026-08-17T00:00:00Z',
            targets: [],
          },
          {
            id: secondModelId,
            model_id: secondModelName,
            display_name: null,
            balance: 'priority',
            is_enabled: true,
            created_at: '2026-08-17T00:00:00Z',
            targets: [],
          },
        ],
      },
    })
  })
  const models = page.waitForResponse('**/api/v1/models')
  await page.goto('/projects/team')
  await (await models).finished()
  await expect(page.locator('#project-name')).toHaveValue('Team')
  return updates
}

test('Project groups and filters model permissions and clears the list when all models are allowed', async ({
  page,
}) => {
  const updates = await openModelAccess(page)
  await expect(page.getByText('Allow all API keys in this project to access every enabled model route.')).toBeVisible()
  await page.setViewportSize({ width: 544, height: 832 })
  const allowAllModels = page.getByRole('switch', { name: 'Allow all models' })
  await expect(allowAllModels).toBeChecked()
  await expect(page.getByRole('combobox', { name: 'Select allowed models' })).toHaveCount(0)
  await allowAllModels.click()
  await expect(allowAllModels).not.toBeChecked()
  const modelPicker = page.locator('#project-model-picker')
  await expect(modelPicker).toContainText('Allowed: 2')
  await modelPicker.click()
  const modelMenu = page.locator('[data-slot="popover-content"]')
  const modelSearch = modelMenu.getByPlaceholder('Search models…')
  await expect(modelSearch).toBeVisible()
  await expect(modelMenu.getByText('GPT 5.6 Sol', { exact: true })).toBeVisible()
  await expect(modelMenu.getByText(modelName, { exact: true })).toBeVisible()
  await modelSearch.fill('GPT 5.6 Sol')
  await expect(modelMenu.getByText(modelName, { exact: true })).toBeVisible()
  await modelSearch.fill('luna')
  await expect(modelMenu.getByText(secondModelName, { exact: true })).toBeVisible()
  await expect(modelMenu.getByText(modelName, { exact: true })).toBeHidden()
  await modelSearch.fill('')
  await modelMenu.getByText(secondModelName, { exact: true }).click()
  await expect(modelPicker).toContainText('Allowed: 1')
  const allowedGroup = modelMenu.getByRole('group', { name: 'Allowed models' })
  const unallowedGroup = modelMenu.getByRole('group', { name: 'Not allowed' })
  await expect(allowedGroup).toBeVisible()
  await expect(unallowedGroup).toBeVisible()
  const [allowedGroupBox, unallowedGroupBox] = await Promise.all([
    allowedGroup.boundingBox(),
    unallowedGroup.boundingBox(),
  ])
  if (!allowedGroupBox || !unallowedGroupBox) throw new Error('Model permission groups are not visible')
  expect(allowedGroupBox.y).toBeLessThan(unallowedGroupBox.y)
  await page.keyboard.press('Escape')
  await page.setViewportSize({ width: 493, height: 832 })

  const rpm = page.locator('#project-rpm')
  await expect(rpm).toHaveValue('')
  await rpm.fill('2')
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
  expect(updates).toEqual([expect.objectContaining({ allow_all_models: false, model_ids: [modelId], rpm_limit: 2 })])

  await page.setViewportSize({ width: 1280, height: 720 })
  await page.reload()
  await expect(rpm).toHaveValue('2')
  await expect(allowAllModels).not.toBeChecked()
  await expect(modelPicker).toContainText('Allowed: 1')
  await allowAllModels.click()
  await expect(allowAllModels).toBeChecked()
  await expect(modelPicker).toHaveCount(0)
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect.poll(() => updates[1]).toMatchObject({ allow_all_models: true, model_ids: [] })
})

test('A project can deny its last model and persist an empty allowlist', async ({ page }) => {
  const updates = await openModelAccess(page, { ...project, allow_all_models: false, model_ids: [modelId] })
  const picker = page.locator('#project-model-picker')
  await expect(picker).toContainText('Allowed: 1')
  await picker.click()
  const menu = page.locator('[data-slot="popover-content"]')
  await menu.getByText('GPT 5.6 Sol', { exact: true }).click()
  await expect(picker).toContainText('Allowed: 0')
  await expect(menu.getByRole('group', { name: 'Allowed models' })).toHaveCount(0)
  await expect(menu.getByRole('group', { name: 'Not allowed' })).toBeVisible()
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
  expect(updates).toEqual([expect.objectContaining({ allow_all_models: false, model_ids: [] })])
  await page.reload()
  await expect(page.locator('#project-allow-all-models')).not.toBeChecked()
  await expect(picker).toContainText('Allowed: 0')
  await picker.click()
  await expect(menu.getByRole('group', { name: 'Not allowed' })).toContainText('GPT 5.6 Sol')
})

const inherited = { mode: 'inherit', override: { mode: 'inherit' }, effective: { enabled: false } }
const generation = { ...inherited, validation: { valid: false, code: 'media_generation_no_eligible_routes' } }
const effective = {
  project_id: project.id,
  web_search: inherited,
  media_understanding: { image: inherited, audio: inherited },
  media_generation: { image: generation, speech: generation },
  reversible_redaction: {
    ...inherited,
    effective: { enabled: false, disabled_builtin_rules: [], global_custom_rule_overrides: {} },
  },
}

test('Project search, understanding and generation overrides save independently and survive reload', async ({
  page,
}) => {
  const enabled = { ...inherited, effective: { enabled: true } }
  const config = {
    ...effective,
    web_search: enabled,
    media_understanding: { ...effective.media_understanding, image: enabled },
    media_generation: { ...effective.media_generation, image: { ...generation, ...enabled } },
  }
  await page.route('**/api/v1/projects/team/effective-config', (route) => route.fulfill({ json: { data: config } }))
  const search = page.locator('[data-slot="card"]').filter({ has: page.getByText('Web search', { exact: true }) })
  const imageSection = (name: string) => page.getByRole('heading', { name, exact: true }).locator('../..')
  const features = [
    { section: imageSection('Image Generation'), path: 'media-generation/image', fields: {} },
    {
      section: imageSection('Image & Document Understanding'),
      path: 'media-understanding/image',
      fields: { model_id: null, thinking_level: null },
    },
    { section: search, path: 'web-search', fields: { backend: null } },
  ]
  await page.goto('/projects/team?view=features')
  for (const { section } of features) {
    await section.getByRole('button', { name: 'Project override' }).click()
    await expect(section.getByRole('switch')).toBeChecked()
    await section.getByRole('switch').click()
  }
  for (const { section, path, fields } of features) {
    const endpoint = `**/api/v1/projects/team/features/${path}`
    await page.route(endpoint, async (route) => {
      const override = route.request().postDataJSON()
      const view = { mode: override.mode, override, effective: override.config, global_enabled: true }
      if (path === 'web-search') config.web_search = view
      else if (path === 'media-understanding/image') config.media_understanding.image = view
      else config.media_generation.image = { ...generation, ...view }
      await route.fulfill({ json: { data: config } })
    })
    const response = page.waitForResponse(endpoint)
    await section.getByRole('button', { name: 'Save', exact: true }).click()
    const request = (await response).request()
    expect(request.method()).toBe('PUT')
    expect(request.postDataJSON()).toEqual({ mode: 'override', config: { enabled: false, ...fields } })
  }
  await page.reload()
  for (const { section } of features) {
    await expect(section.getByRole('switch')).toBeVisible()
    await expect(section.getByRole('switch')).not.toBeChecked()
  }
})
