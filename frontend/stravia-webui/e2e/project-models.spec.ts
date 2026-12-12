import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test('project directory searches only eligible models, copies the calling ID and clears the previous project', async ({
  page,
  context,
}) => {
  await prepareApp(page)
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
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
  await entry.getByRole('button', { name: 'Copy example' }).click()
  const command = await page.evaluate(() => navigator.clipboard.readText())
  expect(command).toContain('"model":"alpha-17"')
  expect(command).toContain('Bearer $STRAVIA_API_KEY')
  expect(command).not.toContain('Morning light')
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
