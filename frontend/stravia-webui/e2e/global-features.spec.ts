import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test('Capability defaults count independent project overrides only after the list loads', async ({ page }) => {
  await prepareApp(page)
  let available = false
  await page.route('**/api/v1/settings/reversible_redaction_enabled', (route) =>
    route.fulfill({ json: { data: 'true' } }),
  )
  const override = { mode: 'override', config: { enabled: false } }
  await page.route('**/api/v1/projects', (route) =>
    available
      ? route.fulfill({
          json: {
            data: [
              {
                id: 'alpha',
                feature_overrides: {
                  media_generation: { image: override, speech: override },
                  media_understanding: { audio: override },
                },
              },
              {
                id: 'beta',
                feature_overrides: { media_generation: { image: override }, web_search: { mode: 'inherit' } },
              },
            ],
          },
        })
      : route.fulfill({ status: 503, json: { code: 'unavailable' } }),
  )
  await page.goto('/admin/features')
  await expect(page.getByText('Could not load project overrides.')).toBeVisible({ timeout: 23000 })
  await expect(page.getByText('Project overrides: 0')).toHaveCount(0)
  available = true
  await page.getByRole('button', { name: 'Retry' }).click()
  const protection = page.getByRole('region', { name: 'Credential Protection' })
  await expect(protection.getByRole('status')).toHaveText('Enabled')
  const generation = page.getByRole('region', { name: 'Media generation' })
  await expect(generation).toContainText(
    /Image generation.*Project overrides: 2.*Speech synthesis.*Project overrides: 1/,
  )
  await expect(page.getByRole('region', { name: 'Media understanding' })).toContainText(
    /Images and documents.*Project overrides: 0.*Audio.*Project overrides: 1/,
  )
  await expect(page.getByRole('region', { name: 'Web search' })).toContainText('Project overrides: 0')
  await generation.getByRole('link', { name: 'Edit' }).click()
  await expect(page.getByRole('switch', { name: 'Enable image generation' })).not.toBeChecked()
  await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Capability defaults' }).click()
  await expect(generation.getByRole('status')).toHaveText(['Disabled', 'Disabled'])
})
