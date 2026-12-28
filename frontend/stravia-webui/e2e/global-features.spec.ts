import { settingResponse } from './prepare-app'
import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test('Capability defaults count independent project overrides only after the list loads', async ({ page }) => {
  await prepareApp(page)
  let available = false
  await page.route('**/api/v1/settings/reversible_redaction_enabled', (route) =>
    route.fulfill({ json: { data: settingResponse(route, 'true') } }),
  )
  const override = { mode: 'override', config: { enabled: false } }
  await page.route('**/api/v1/projects', (route) =>
    available
      ? route.fulfill({
          json: {
            data: {
              items: [
                {
                  id: 'alpha',
                  name: 'Alpha',
                  feature_overrides: {
                    media_generation: { image: override, speech: override },
                    media_understanding: { audio: override },
                  },
                },
                {
                  id: 'beta',
                  name: 'Beta',
                  feature_overrides: { media_generation: { image: override }, web_search: { mode: 'inherit' } },
                },
              ],
              total: 2,
            },
          },
        })
      : route.fulfill({ status: 503, json: { code: 'unavailable' } }),
  )
  await page.goto('/admin/features')
  await expect(page.getByText('Could not load project overrides.')).toBeVisible({ timeout: 23000 })
  await expect(page.getByText('Inherited by all projects')).toHaveCount(0)
  available = true
  await page.getByRole('button', { name: 'Retry' }).click()
  const protection = page.getByRole('region', { name: 'Credential Protection' })
  await expect(protection.getByRole('status')).toHaveText('Enabled')
  const generation = page.getByRole('region', { name: 'Media generation' })
  await expect(generation).toContainText(/Image generation.*2 project overrides.*Speech synthesis.*1 project override/)
  await expect(page.getByRole('region', { name: 'Media understanding' })).toContainText(
    /Images and documents.*Inherited by all projects.*Audio.*1 project override/,
  )
  await expect(page.getByRole('region', { name: 'Web search' })).toContainText('Inherited by all projects')
  await generation.getByRole('link', { name: 'Configure' }).click()
  await expect(page.getByRole('switch', { name: 'Enable image generation' })).not.toBeChecked()
  await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Global defaults' }).click()
  await expect(generation.getByRole('status')).toHaveText(['Disabled', 'Disabled'])
})
