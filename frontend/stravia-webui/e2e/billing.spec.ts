import { expect, test } from '@playwright/test'

import { prepareApp } from './prepare-app'

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({
      json: { data: { items: [{ id: 'default', name: 'Default project', is_default: true }], total: 1 } },
    }),
  )
})

test('a stale quota GET cannot restore a removed limit', async ({ page }) => {
  await page.clock.install()
  let reads = 0
  const delayed = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  const delivered = Promise.withResolvers<void>()
  await page.route('**/api/v1/user-quota/rpm', async (route) => {
    const write = route.request().method() === 'PUT'
    const old = !write && ++reads === 2
    if (old) {
      delayed.resolve()
      await release.promise
    }
    await route.fulfill({ json: { data: { rpm_limit: write ? null : 27 } } })
    if (old) delivered.resolve()
  })
  await page.goto('/settings?view=general')
  const section = page.locator('#user-limits')
  await expect(section).toContainText('27 RPM')
  await page.clock.fastForward(20000)
  await page.evaluate(() => {
    window.dispatchEvent(new Event('offline'))
    window.dispatchEvent(new Event('online'))
  })
  await delayed.promise
  try {
    await section.getByRole('button', { name: 'Remove personal RPM limit' }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Remove limit' }).click()
    await expect(section).toBeHidden()
  } finally {
    release.resolve()
  }
  await delivered.promise
  await page.clock.runFor(100)
  await expect(section).toBeHidden()
})
test('currency verification allows closing while a conflict read is pending', async ({ page }) => {
  const pending = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  let wrote = false
  await page.route('**/api/v1/currency', async (route) => {
    if (route.request().method() === 'PUT') {
      wrote = true
      return route.fulfill({ status: 409, json: { commit_state: 'none', message: 'private', code: 'HTTP_409' } })
    }
    if (wrote) {
      pending.resolve()
      await release.promise
    }
    await route.fulfill({
      json: {
        data: {
          custom: { symbol: 'Y', usd_rate: wrote ? '9' : '7', first_rate: '7', configured_at: '2026-01-01T00:00:00Z' },
        },
      },
    })
  })
  await page.goto('/settings?view=general')
  await page.getByRole('button', { name: 'Edit Display currency' }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await sheet.getByLabel('1 USD equals').fill('8')
  await sheet.getByRole('button', { name: 'Save currency' }).click()
  await pending.promise
  try {
    await expect(sheet.getByRole('button', { name: 'Save currency' })).toBeDisabled()
    await expect(sheet).not.toContainText('private')
    await sheet.getByRole('button', { name: 'Cancel' }).click()
    await page.getByRole('button', { name: 'Discard changes' }).click()
    await expect(sheet).toBeHidden()
    await expect(page.getByRole('button', { name: 'Edit Display currency' })).toBeHidden()
  } finally {
    release.resolve()
  }
  await expect(page.locator('#currency')).toContainText('1 USD = 9.00')
})

test('custom currency requires first-save confirmation and shows the frozen summary', async ({ page }) => {
  let currency: Record<string, string> | null = null
  let savedInput: unknown

  await page.route('**/api/v1/currency', async (route) => {
    if (route.request().method() === 'PUT') {
      savedInput = route.request().postDataJSON()
      currency = { symbol: '¥', usd_rate: '8', first_rate: '8', configured_at: '2026-10-28T08:00:00Z' }
    }
    await route.fulfill({ json: { data: { custom: currency } } })
  })

  await page.setViewportSize({ width: 1279, height: 900 })
  await page.goto('/settings?view=general')
  const row = page.locator('[data-slot="setting-row"]').filter({ hasText: 'Display currency' })
  await expect(row).toContainText('Not configured')
  await row.getByRole('button', { name: 'Edit Display currency', exact: true }).click()

  const sheet = page.locator('[data-slot="sheet-content"]')
  await expect(sheet.getByRole('heading', { name: 'Set custom currency' })).toBeVisible()
  await sheet.getByLabel('Currency symbol').fill('¥')
  await sheet.getByLabel('1 USD equals').fill('8')
  await sheet.getByRole('button', { name: 'Save currency' }).click()

  const confirmation = page.getByRole('alertdialog', { name: 'Set custom currency?' })
  await expect(confirmation).toContainText('it cannot be removed')
  await expect(confirmation).toContainText('spend limits are converted')
  await confirmation.getByRole('button', { name: 'Set custom currency' }).click()

  await expect(row).toContainText('¥ · 1 USD = 8.00')
  expect(savedInput).toEqual({ symbol: '¥', usd_rate: '8' })
})

test('API Key spend limit, spent amount, and reset use the display currency', async ({ page }) => {
  let apiKey = {
    id: 'key-billing',
    key: 'sk-billing',
    name: 'Billing client',
    rpm_limit: null,
    spend_limit: '36' as string | null,
    spend: { spent: '12.5', reset_at: null as string | null, next_reset_at: null },
    spend_available: '23.5',
    spend_reset_policy: null,
    is_enabled: true,
    project_id: 'default',
    transparent_injection_enabled: false,
    expires_at: null,
    created_at: '2026-10-01T00:00:00Z',
    updated_at: '2026-10-01T00:00:00Z',
  }
  let savedInput: Record<string, unknown> | undefined

  await page.route('**/api/v1/currency', async (route) => {
    await route.fulfill({
      json: {
        data: { custom: { symbol: '¥', usd_rate: '8', first_rate: '8', configured_at: '2026-10-28T08:00:00Z' } },
      },
    })
  })
  await page.route('**/api/v1/api-keys/key-billing/spend/reset', async (route) => {
    apiKey = {
      ...apiKey,
      spend: { spent: '0', reset_at: '2026-10-28T09:00:00Z', next_reset_at: null },
      spend_available: apiKey.spend_limit ?? '0',
    }
    await route.fulfill({ json: { data: apiKey.spend } })
  })
  await page.route('**/api/v1/api-keys/key-billing', async (route) => {
    if (route.request().method() === 'PATCH') {
      savedInput = route.request().postDataJSON() as Record<string, unknown>
      apiKey = { ...apiKey, spend_limit: savedInput.spend_limit as string | null }
    }
    await route.fulfill({ json: { data: apiKey } })
  })
  await page.route('**/api/v1/api-keys', async (route) => {
    await route.fulfill({ json: { data: { items: [apiKey], total: 1 } } })
  })

  await page.setViewportSize({ width: 1279, height: 900 })
  await page.goto('/api-keys/key-billing')
  await expect(page.getByRole('heading', { name: 'Billing client' })).toBeVisible()
  const limit = page.locator('#api-key-spend-limit')
  await expect(limit).toHaveValue('36')
  await expect(page.getByText('¥12.50', { exact: true })).toBeVisible()
  await expect(page.getByText('Never', { exact: true })).toBeVisible()

  await page.getByRole('button', { name: 'Reset spent', exact: true }).click()
  const confirmation = page.getByRole('alertdialog', { name: 'Reset spent amount?' })
  await expect(confirmation).toContainText('Billing records and usage statistics are kept')
  await confirmation.getByRole('button', { name: 'Reset spent', exact: true }).click()
  await expect(page.getByText('¥0.00', { exact: true })).toBeVisible()
  await expect(page.getByText('Never', { exact: true })).toHaveCount(0)

  await limit.fill('50')
  await page.getByRole('button', { name: 'Save API Key', exact: true }).click()
  await expect(page).toHaveURL(/\/api-keys$/)
  expect(savedInput?.spend_limit).toBe('50')
})

test('API Key list shows the available balance in the display currency and Unlimited without a spend limit', async ({
  page,
}) => {
  const base = {
    rpm_limit: null,
    is_enabled: true,
    project_id: 'default',
    transparent_injection_enabled: false,
    expires_at: null,
    created_at: '2026-10-01T00:00:00Z',
    updated_at: '2026-10-01T00:00:00Z',
  }
  const apiKeys = [
    {
      ...base,
      id: 'key-capped',
      key: 'sk-capped',
      name: 'Capped client',
      spend_limit: '36',
      spend: { spent: '12.499', reset_at: null, next_reset_at: null },
      spend_reset_policy: null,
      spend_available: '23.501',
    },
    {
      ...base,
      id: 'key-exhausted',
      key: 'sk-exhausted',
      name: 'Exhausted client',
      spend_limit: '10',
      spend: { spent: '12', reset_at: null, next_reset_at: null },
      spend_reset_policy: null,
      spend_available: '0',
    },
    {
      ...base,
      id: 'key-unlimited',
      key: 'sk-unlimited',
      name: 'Unlimited client',
      spend_limit: null,
      spend: { spent: '3', reset_at: null, next_reset_at: null },
      spend_reset_policy: null,
      spend_available: null,
    },
  ]

  await page.route('**/api/v1/currency', async (route) => {
    await route.fulfill({
      json: {
        data: { custom: { symbol: '¥', usd_rate: '8', first_rate: '8', configured_at: '2026-10-28T08:00:00Z' } },
      },
    })
  })
  await page.route('**/api/v1/api-keys', async (route) => {
    await route.fulfill({ json: { data: { items: apiKeys, total: apiKeys.length } } })
  })

  await page.setViewportSize({ width: 1279, height: 900 })
  await page.goto('/api-keys')
  await expect(page.getByRole('columnheader', { name: 'Available balance' })).toBeVisible()
  await expect(page.getByRole('columnheader', { name: 'Model access' })).toHaveCount(0)
  const row = (name: string) => page.getByRole('row').filter({ hasText: name })
  await expect(row('Capped client')).toContainText('¥23.50')
  await expect(row('Exhausted client')).toContainText('¥0.00')
  await expect(row('Unlimited client')).toContainText('Unlimited')
})
