import { routePage } from './prepare-app'
import { expect, test } from '@playwright/test'

import { prepareApp } from './prepare-app'

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

test('experimental features stay hidden by default across navigation, direct routes, models, logs, and stats', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 })
  const workerRequests: string[] = []
  await page.route('**/api/v1/workers**', async (route) => {
    workerRequests.push(new URL(route.request().url()).pathname)
    await route.fulfill({ json: { data: [] } })
  })
  await page.route('**/api/v1/stats/workers**', async (route) => {
    workerRequests.push(new URL(route.request().url()).pathname)
    await route.fulfill({ json: { data: [] } })
  })

  await page.goto('/admin/settings')
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  await expect(navigation.locator('a[href="/admin/workers"]')).toHaveCount(0)

  // Direct visits to /admin/workers and /admin/workers/[id] render the gate without starting worker fetches.
  for (const path of ['/admin/workers', '/admin/workers/worker-demo']) {
    await page.goto(path)
    await expect(page.getByRole('heading', { level: 1, name: 'Workers' })).toBeVisible()
    const settingsLink = page.getByRole('main').locator('a[href="/account#experimental-features"]')
    await expect(settingsLink).toBeVisible()
    await expect(page.getByRole('button', { name: /Add remote worker/i })).toHaveCount(0)
  }

  // Models empty state does not mention or link to workers.
  await page.goto('/admin/models')
  await expect(page.getByText('Connect a provider first')).toBeVisible()
  await expect(page.getByRole('main').locator('a[href="/admin/workers"]')).toHaveCount(0)

  // Logs and Stats stay quiet and avoid worker API fetches while disabled.
  await page.goto('/logs')
  await expect(page.getByRole('heading', { level: 1 })).toBeVisible()
  await page.goto('/stats')
  await expect(page.getByRole('heading', { level: 1 })).toBeVisible()

  expect(workerRequests).toEqual([])
})

test('toggling experimental features in Personal settings reveals and hides workers immediately and persists across reloads', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 })
  await page.route('**/api/v1/workers/events**', (route) =>
    route.fulfill({ contentType: 'text/event-stream', body: '' }),
  )

  // Start from the gated /admin/workers route and follow its link to Personal settings.
  await page.goto('/admin/workers')
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  await expect(navigation.locator('a[href="/admin/workers"]')).toHaveCount(0)

  await page.getByRole('main').locator('a[href="/account#experimental-features"]').click()
  await expect(page).toHaveURL(/\/account#experimental-features$/)

  const section = page.locator('#experimental-features')
  await expect(section).toBeVisible()
  const toggle = section.locator('#experimental-features-enabled')
  await expect(toggle).toHaveAttribute('aria-checked', 'false')

  // Enable experimental features: takes effect immediately without toast or save button.
  await toggle.click()
  await expect(toggle).toHaveAttribute('aria-checked', 'true')
  await expect(page.locator('[data-sonner-toast]')).toHaveCount(0)
  await navigation.locator('a[href="/admin"]').click()
  await expect(navigation.getByRole('link', { name: 'Workers', exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Personal menu' }).click()
  await page.getByRole('menuitem', { name: 'Personal settings' }).click()
  await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-experimental-features'))).toBe('true')

  // Persistence across full reload.
  await page.reload()
  await expect(page.locator('#experimental-features-enabled')).toHaveAttribute('aria-checked', 'true')

  // Navigating to /admin/workers now mounts the real Workers page.
  await page.goto('/admin')
  await navigation.locator('a[href="/admin/workers"]').click()
  await expect(page).toHaveURL(/\/workers$/)
  await expect(page.getByRole('main').locator('a[href="/account#experimental-features"]')).toHaveCount(0)
  await expect(page.getByRole('button', { name: /Add remote worker/i })).toBeVisible()

  // Turn experimental features back off: hides sidebar item and re-gates /admin/workers.
  await page.goto('/account')
  await page.locator('#experimental-features-enabled').click()
  await expect(page.locator('#experimental-features-enabled')).toHaveAttribute('aria-checked', 'false')
  await navigation.locator('a[href="/admin"]').click()
  await expect(navigation.getByRole('link', { name: 'Workers', exact: true })).toHaveCount(0)
  await expect.poll(() => page.evaluate(() => localStorage.getItem('stravia-experimental-features'))).toBeNull()

  await page.goto('/admin/workers')
  await expect(page.getByRole('main').locator('a[href="/account#experimental-features"]')).toBeVisible()
})

test('a managed worker keeps its task history across tabs without exposing desktop controls in a browser', async ({
  page,
}) => {
  await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
  const worker = {
    id: 'edge-a',
    name: 'Edge A',
    deployment_mode: 'managed_sidecar',
    admin_state: 'active',
    connection_state: 'online',
    installed_model_count: 0,
    route_count: 0,
    active_task_ids: [],
    active_downloads: [],
    available_capabilities: [],
    capability_slots: [],
    tags: [],
    active_component_job_ids: [],
    credentials: [],
  }
  await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: routePage([worker]) } }))
  await page.route('**/api/v1/workers/events**', (route) =>
    route.fulfill({ contentType: 'text/event-stream', body: '' }),
  )
  await page.route('**/api/v1/workers/edge-a', (route) => route.fulfill({ json: { data: worker } }))
  await page.route('**/api/v1/workers/edge-a/tasks**', (route) =>
    route.fulfill({
      json: {
        data: {
          items: [
            {
              id: 'task-a',
              model_id: 'edge-a-voice',
              kind: 'inference_task',
              status: 'completed',
              active: false,
              timestamp_ms: 1788883200000,
              interaction_id: 'voice-1',
            },
          ],
          has_more: false,
        },
      },
    }),
  )
  await page.goto('/admin/workers/edge-a?view=routes')
  await expect(page.getByText('No model routes reference this worker yet.')).toBeVisible()
  await page.getByRole('navigation', { name: 'Worker details' }).getByRole('link', { name: 'Tasks' }).click()
  await expect(page).toHaveURL('/admin/workers/edge-a?view=tasks')
  await page.reload()
  await expect(page.getByText('edge-a-voice')).toBeVisible()
  await expect(page.locator('a[href="/admin/logs?interaction=voice-1"]')).toBeVisible()
  await page.getByRole('button', { name: 'More actions for Edge A' }).click()
  await expect(page.getByRole('menu')).toBeVisible()
  await expect(page.getByRole('menuitem', { name: /Restart local worker|Open logs/ })).toHaveCount(0)
})

test('model editor hides worker backend source when experimental features are off and shows it when enabled', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 })
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: {
        data: routePage([
          {
            id: 'provider-1',
            name: 'OpenAI',
            protocol: 'openai-compatible',
            base_url: 'https://api.openai.com/v1',
            use_proxy: false,
            is_enabled: true,
            model_inventory: {
              total: 1,
              available: 1,
              route_purposes: ['inference'],
              in_progress: false,
              last_check: null,
            },
            created_at: '',
            updated_at: '',
          },
        ]),
      },
    }),
  )
  await page.route('**/api/v1/providers/provider-1/models', (route) =>
    route.fulfill({
      json: {
        data: {
          ...routePage([
            { id: 'gpt-4o', name: 'GPT-4o', available: true, route_purposes: ['inference'], specification: {} },
          ]),
        },
      },
    }),
  )

  // OFF: Target source segmented control is hidden.
  await page.goto('/models/new')
  await page.getByRole('button', { name: 'Add destination' }).click()
  await expect(page.getByRole('dialog')).toBeVisible()
  await expect(page.getByRole('radiogroup', { name: 'Target source' })).toHaveCount(0)

  // Enable experimental features and reload.
  await page.evaluate(() => localStorage.setItem('stravia-experimental-features', 'true'))
  await page.goto('/models/new')
  await page.getByRole('button', { name: 'Add destination' }).click()
  const sourceGroup = page.getByRole('radiogroup', { name: 'Target source' })
  await expect(sourceGroup).toBeVisible()
  await expect(sourceGroup.getByRole('radio', { name: 'Worker', exact: true })).toBeVisible()
})
