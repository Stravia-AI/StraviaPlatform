import { expect, test } from '@playwright/test'
import type { Locator, Page, Route } from '@playwright/test'

import { prepareApp } from './prepare-app'

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({
      json: {
        data: {
          items: [
            { id: 'default', name: 'Default project', is_default: true, allow_all_models: true, model_ids: [] },
            { id: 'team', name: 'Team', is_default: false, allow_all_models: false, model_ids: [] },
          ],
          total: 2,
        },
      },
    }),
  )
})

test('API Key editor discards secret drafts and persists the transparent injection switch', async ({ page }) => {
  let writes = 0
  let persistedKey = {
    id: 'key-advanced',
    key: 'sk-advanced',
    name: 'Advanced client',
    rpm_limit: null,
    is_enabled: true,
    project_id: 'default',
    transparent_injection_enabled: true,
    history_recall_enabled: false,
    expires_at: null,
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
  }

  await page.route('**/api/v1/api-keys/key-advanced', async (route) => {
    writes += 1
    const input = route.request().postDataJSON()
    persistedKey = { ...persistedKey, ...input }
    await route.fulfill({ json: { data: persistedKey } })
  })
  await page.route('**/api/v1/api-keys', async (route) => {
    await route.fulfill({ json: { data: { items: [persistedKey], total: 1 } } })
  })

  await page.setViewportSize({ width: 1279, height: 800 })
  await page.goto('/api-keys')
  const tableContainer = page.locator('[data-slot="table-container"]')
  await expect(tableContainer).toBeVisible()
  expect(await tableContainer.evaluate((element) => element.scrollWidth)).toBeLessThanOrEqual(
    await tableContainer.evaluate((element) => element.clientWidth),
  )
  const advancedClient = page.getByRole('button', { name: 'Advanced client', exact: true })
  await advancedClient.click()
  const editor = page.locator('[data-slot="sheet-content"]')
  await expect(editor.getByRole('heading', { name: 'Edit API Key' })).toBeVisible()
  await expect(page).toHaveURL(/\/api-keys$/)
  const secret = editor.getByLabel('API key', { exact: true })
  await expect(secret).toHaveAttribute('type', 'password')
  await secret.fill('sk-edited-secret')
  await editor.getByRole('button', { name: 'Show API key', exact: true }).click()
  await expect(secret).toHaveAttribute('type', 'text')
  await expect(secret).toHaveValue('sk-edited-secret')
  await editor.getByRole('button', { name: 'Hide API key', exact: true }).click()
  await expect(secret).toHaveAttribute('type', 'password')
  await expect(secret).toHaveValue('sk-edited-secret')
  await editor.getByRole('button', { name: 'Show API key', exact: true }).click()
  await editor.getByRole('button', { name: 'Cancel', exact: true }).click()
  // 编辑过密钥的草稿：取消先确认，放弃后才关闭。
  await page
    .getByRole('alertdialog', { name: 'Discard unsaved changes?' })
    .getByRole('button', { name: 'Discard changes' })
    .click()
  await expect(editor).toBeHidden()
  expect(writes).toBe(0)
  await advancedClient.click()
  await expect(secret).toHaveAttribute('type', 'password')
  await expect(secret).toHaveValue('')
  const injection = editor.locator('#api-key-transparent-injection')
  const recall = editor.getByRole('switch', { name: 'History recall' })
  await expect(recall).not.toBeChecked()
  await expect(injection).toBeChecked()
  await expect(editor.locator('#api-key-project')).toHaveText('Default project')
  for (const enabled of [false, true]) {
    await injection.click()
    await recall.click()
    await expect(recall).toBeChecked({ checked: !enabled })
    await expect(injection).toBeChecked({ checked: enabled })
    await editor.getByRole('button', { name: 'Save API Key' }).click()
    await expect(editor).toBeHidden()
    expect(persistedKey.transparent_injection_enabled).toBe(enabled)
    expect(persistedKey.history_recall_enabled).toBe(!enabled)
    await page.reload()
    await advancedClient.click()
    await expect(recall).toBeChecked({ checked: !enabled })
    await expect(injection).toBeChecked({ checked: enabled })
  }
  expect(writes).toBe(2)
})

test('Creating and reassigning a key changes the project without copying its model or feature policy', async ({
  page,
}) => {
  let key = { ...advancedKey, project_id: 'team', project_name: 'Team' }
  const writes: Record<string, unknown>[] = []
  await page.route('**/api/v1/api-keys', async (route) => {
    if (route.request().method() === 'POST') {
      const input = route.request().postDataJSON()
      writes.push(input)
      key = { ...key, ...input, project_name: 'Default project' }
      await route.fulfill({ json: { data: key } })
    } else {
      await route.fulfill({ json: { data: { items: writes.length ? [key] : [], total: writes.length ? 1 : 0 } } })
    }
  })
  await page.route('**/api/v1/api-keys/key-layout', async (route) => {
    expect(route.request().method()).toBe('PATCH')
    const input = route.request().postDataJSON()
    writes.push(input)
    key = { ...key, ...input }
    await route.fulfill({ json: { data: key } })
  })
  await page.route('**/api/v1/api-keys/key-layout/rebind', async (route) => {
    const input = route.request().postDataJSON()
    writes.push(input)
    key = { ...key, ...input, project_name: 'Team', history_recall_enabled: false }
    await route.fulfill({ json: { data: key } })
  })
  await page.goto('/admin/api-keys')
  await page.getByRole('button', { name: 'Create first API Key' }).click()
  const editor = page.locator('[data-slot="sheet-content"]')
  const project = editor.locator('#api-key-project')
  await expect(project).toHaveText('Default project')
  const recall = editor.getByRole('switch', { name: 'History recall' })
  await expect(recall).not.toBeChecked()
  await recall.click()
  await editor.getByLabel('Name', { exact: true }).fill('New client')
  const save = editor.getByRole('button', { name: 'Save API Key' })
  await save.click()
  await editor.getByRole('button', { name: 'Done' }).click()
  const client = page.getByRole('button', { name: 'New client', exact: true })
  await client.click()
  await expect(project).toHaveText('Default project')
  await expect(recall).toBeChecked()
  await project.click()
  await page.getByRole('option', { name: 'Team' }).click()
  await expect(project).toHaveText('Team')
  await expect(editor.getByText('Changing projects will turn off history recall.', { exact: false })).toBeVisible()
  await expect(recall).toBeDisabled()
  await expect(recall).not.toBeChecked()
  await expect(editor.getByRole('switch', { name: 'Allow all models' })).toHaveCount(0)
  await save.click()
  const confirm = page.getByRole('alertdialog', { name: 'Move API Key?' })
  await expect(confirm).toContainText('from Default project to Team')
  await expect(confirm).toContainText('Past requests, usage and charges stay')
  await expect(confirm).toContainText('History recall will be revoked')
  await confirm.getByRole('button', { name: 'Cancel' }).click()
  await expect(project).toHaveText('Team')
  expect(writes).toHaveLength(1)
  await save.click()
  await confirm.getByRole('button', { name: 'Move API Key' }).click()
  await expect(editor).toBeHidden()
  const common = { name: 'New client', rpm_limit: null, spend_limit: null, transparent_injection_enabled: false }
  expect(writes).toEqual([{ ...common, project_id: 'default', history_recall_enabled: true }, { project_id: 'team' }])
  await page.reload()
  await expect(page.getByRole('cell').getByRole('link', { name: 'Team' })).toHaveAttribute('href', '/projects/team')
  await client.click()
  await expect(project).toHaveText('Team')
  await expect(recall).toBeEnabled()
  await expect(recall).not.toBeChecked()
  await recall.click()
  await save.click()
  await expect(editor).toBeHidden()
  expect(writes[2]).toEqual({ history_recall_enabled: true })
})

test('global project filters survive reload and preselect the owner even with no matching keys', async ({ page }) => {
  await page.route('**/api/v1/api-keys', (route) =>
    route.fulfill({ json: { data: { items: [advancedKey], total: 1 } } }),
  )
  await page.route('**/api/v1/api-keys?project_id=team', (route) =>
    route.fulfill({ json: { data: { items: [], total: 0 } } }),
  )
  await page.goto('/admin/api-keys')
  const filter = page.getByRole('combobox', { name: 'Project' })
  await expect(page.getByRole('button', { name: 'Layout client', exact: true })).toBeVisible()
  await filter.click()
  await page.getByRole('option', { name: 'Team' }).click()
  await expect(page.getByText('No matching API keys')).toBeVisible()
  await page.reload()
  await expect(filter).toHaveText('Team')
  await expect(page.getByRole('button', { name: 'Layout client', exact: true })).toHaveCount(0)
  await page.getByRole('button', { name: 'Create API Key' }).click()
  await expect(page.getByRole('dialog').locator('#api-key-project')).toHaveText('Team')
  await page.getByRole('button', { name: 'Cancel' }).click()
  await expect(page.getByRole('dialog')).toBeHidden()
  await filter.click()
  await page.getByRole('option', { name: 'All projects' }).click()
  await expect(page.getByRole('button', { name: 'Layout client', exact: true })).toBeVisible()
})

test('API Key editor keeps optional help in tooltips and required scope visible at every width', async ({ page }) => {
  await page.route('**/api/v1/api-keys', async (route) => {
    await route.fulfill({ json: { data: { items: [], total: 0 } } })
  })

  for (const width of [1920, 390]) {
    await page.setViewportSize({ width, height: 900 })
    await page.goto('/api-keys')
    await page.getByRole('button', { name: 'Create first API Key' }).click()
    const overlay = page.locator('[data-slot="sheet-content"]')
    await expect(overlay.getByRole('heading', { name: 'Create API Key' })).toBeVisible()

    // Optional explanations live only in the question-mark tooltip and never add a visible line under the label.
    await expect(overlay.getByText('Leave empty for no limit', { exact: false })).toHaveCount(0)
    const rpm = overlay.locator('[data-slot="field"]').filter({ has: page.locator('#api-key-rpm-limit') })
    const help = rpm.getByRole('button', { name: 'More about this field' })
    await help.focus()
    await expect(page.locator('[data-slot="tooltip-content"]')).toContainText('Leave empty for no limit')
    await page.keyboard.press('Escape')
    await expect(page.locator('[data-slot="tooltip-content"]')).toHaveCount(0)
    // 点击同样可以打开问号提示。
    await help.click()
    await expect(page.locator('[data-slot="tooltip-content"]')).toContainText('Leave empty for no limit')
    await page.keyboard.press('Escape')
    await expect(page.locator('[data-slot="tooltip-content"]')).toHaveCount(0)

    // Access scope is required information and stays visible without hover.
    await expect(overlay.locator('#api-key-project')).toHaveText('Default project')
    await expect(
      overlay.getByText(/selected features.*temporary upload credentials.*direct API key uploads/),
    ).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  }
})

test.describe('touch help', () => {
  test.use({ hasTouch: true })

  test('question-mark help opens on tap and closes with Escape', async ({ page }) => {
    await page.route('**/api/v1/api-keys', async (route) => {
      await route.fulfill({ json: { data: { items: [], total: 0 } } })
    })
    await page.setViewportSize({ width: 390, height: 844 })
    await page.goto('/api-keys')
    await page.getByRole('button', { name: 'Create first API Key' }).click()
    const overlay = page.locator('[data-slot="sheet-content"]')
    const rpm = overlay.locator('[data-slot="field"]').filter({ has: page.locator('#api-key-rpm-limit') })
    const help = rpm.getByRole('button', { name: 'More about this field' })
    await help.tap()
    await expect(page.locator('[data-slot="tooltip-content"]')).toContainText('Leave empty for no limit')
    // 轻触触发器不会立刻关闭提示；Escape 关闭。
    await help.tap()
    await expect(page.locator('[data-slot="tooltip-content"]')).toContainText('Leave empty for no limit')
    await page.keyboard.press('Escape')
    await expect(page.locator('[data-slot="tooltip-content"]')).toHaveCount(0)
  })
})

test('API Key direct page titles itself with the key name, falls back to its ID, and keeps recovery when missing', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  const apiKey = {
    id: 'key-direct',
    key: 'sk-direct',
    name: 'Direct client',
    rpm_limit: null,
    is_enabled: true,
    project_id: 'default',
    transparent_injection_enabled: false,
    history_recall_enabled: false,
    expires_at: null,
    created_at: '2026-08-17T00:00:00Z',
    updated_at: '2026-08-17T00:00:00Z',
  }
  const unnamedKey = { ...apiKey, id: 'key-unnamed', key: 'sk-unnamed', name: '' }
  await page.route('**/api/v1/api-keys', (route) =>
    route.fulfill({ json: { data: { items: [apiKey, unnamedKey], total: 2 } } }),
  )

  await page.goto('/api-keys/key-direct')
  const title = page.getByRole('heading', { level: 1 })
  await expect(title).toHaveText('Direct client')
  await expect(page.getByRole('heading', { name: 'Edit API Key' })).toHaveCount(0)
  await expect(page.locator('header').filter({ has: title }).locator('p')).toHaveCount(0)

  await page.goto('/api-keys/key-unnamed')
  await expect(title).toHaveText('key-unnamed')

  await page.goto('/api-keys/key-missing')
  await expect(title).toHaveText('API Key not found')
  await expect(page.getByRole('link', { name: 'Back to API Keys' })).toHaveAttribute('href', '/admin/api-keys')
})

test.describe('local key reset times', () => {
  test.use({ timezoneId: 'UTC' })

  test('key spend cycle keeps day 31 when an equivalent device zone has a short next month', async ({ page }) => {
    const key = {
      ...advancedKey,
      spend_limit: '20',
      spend_available: '20',
      spend_reset_policy: { type: 'monthly', day: 31, time: '12:00', timezone: 'Etc/UTC' },
      spend: { spent: '0', reset_at: null, next_reset_at: '2030-02-28T12:00:00Z' },
    }
    let preview: unknown
    await page.route('**/api/v1/api-keys', (route) => route.fulfill({ json: { data: { items: [key], total: 1 } } }))
    await page.route('**/api/v1/spend/preview', (route) => {
      preview = route.request().postDataJSON()
      return route.fulfill({ json: { data: { next_reset_at: '2030-02-28T15:00:00Z' } } })
    })
    await page.goto('/api-keys/key-layout')
    await expect(page.getByLabel('Day of month')).toHaveValue('31')
    await page.getByLabel('Reset time').fill('15:00')
    await expect.poll(() => preview).toEqual({ type: 'monthly', day: 31, time: '15:00', timezone: 'UTC' })
  })

  test('key spend cycle keeps an unrecognized saved schedule when changing the amount', async ({ page }) => {
    const key = {
      ...advancedKey,
      spend_limit: '20',
      spend_available: '20',
      spend_reset_policy: {
        type: 'interval_days',
        days: 7,
        first_reset_date: '2030-01-01',
        time: '12:00',
        timezone: 'Unknown/Region',
      },
      spend: { spent: '0', reset_at: null, next_reset_at: '2030-01-01T12:00:00Z' },
    }
    let update: unknown
    await page.route('**/api/v1/api-keys', (route) => route.fulfill({ json: { data: { items: [key], total: 1 } } }))
    await page.route('**/api/v1/api-keys/key-layout', (route) => {
      if (route.request().method() === 'PATCH') update = route.request().postDataJSON()
      return route.fulfill({ json: { data: key } })
    })
    await page.goto('/api-keys/key-layout')
    await expect(page.getByRole('button', { name: 'Replace schedule' })).toBeVisible()
    await page.locator('#api-key-spend-limit').fill('25')
    await page.getByRole('button', { name: 'Save API Key' }).click()
    await expect.poll(() => update).toEqual({ spend_limit: '25' })
  })

  test('key spend cycle uses a calendar anchor, preserves its schedule on reset and clears it with the limit', async ({
    page,
  }) => {
    const policy = { type: 'interval_days', days: 14, first_reset_date: '2020-01-01', time: '22:45', timezone: 'UTC' }
    const next = '2030-01-02T22:45:00Z'
    let key = {
      ...advancedKey,
      spend: { spent: '5', reset_at: null as string | null, next_reset_at: next },
      spend_available: '15',
    }
    let created: unknown
    let preview: unknown
    let update: unknown
    await page.route('**/api/v1/spend/preview', (route) => {
      preview = route.request().postDataJSON()
      return route.fulfill({ json: { data: { next_reset_at: next } } })
    })
    await page.route('**/api/v1/api-keys', (route) => {
      if (route.request().method() !== 'POST')
        return route.fulfill({ json: { data: { items: created ? [key] : [], total: created ? 1 : 0 } } })
      const input = route.request().postDataJSON()
      created = input
      key = { ...key, ...input }
      return route.fulfill({ json: { data: key } })
    })
    await page.route('**/api/v1/api-keys/key-layout/spend/reset', (route) => {
      key.spend = { spent: '0', reset_at: '2030-01-03T00:00:00Z', next_reset_at: '2030-01-16T22:45:00Z' }
      key.spend_available = '20'
      return route.fulfill({ json: { data: key.spend } })
    })
    await page.route('**/api/v1/api-keys/key-layout', (route) => {
      update = route.request().postDataJSON()
      return route.fulfill({ json: { data: { ...key, spend_limit: null, spend_reset_policy: null } } })
    })
    await page.goto('/admin/api-keys')
    await page.getByRole('button', { name: 'Create first API Key' }).click()
    const editor = page.locator('[data-slot="sheet-content"]')
    await editor.getByLabel('Name', { exact: true }).fill('Scheduled client')
    const amount = editor.locator('#api-key-spend-limit')
    await amount.fill('20')
    await editor.locator('#api-key-spend-limit-mode').click()
    await page.getByRole('option', { name: 'Every N days' }).click()
    await editor.getByLabel('Interval (days)').fill('14')
    await editor.getByLabel('First reset date').fill('2020-01-02')
    await editor.getByRole('button', { name: 'Choose date', exact: true }).click()
    await page.getByRole('gridcell').filter({ hasText: /^1$/ }).first().click()
    await page.getByRole('button', { name: 'Confirm', exact: true }).click()
    await editor.getByLabel('Reset time').fill('22:45')
    await expect.poll(() => preview).toEqual(policy)
    await expect(editor).toContainText('22:45. Available after reset: $20.00')
    const save = editor.getByRole('button', { name: 'Save API Key' })
    await save.click()
    await editor.getByRole('button', { name: 'Done' }).click()
    expect(created).toMatchObject({ spend_limit: '20', spend_reset_policy: policy })
    const row = page.getByRole('row').filter({ hasText: 'Scheduled client' })
    await expect(row).toContainText('Every 14 days')
    await expect(row).toContainText('Next reset: 01/02/2030, 22:45')
    await row.getByRole('button', { name: 'Scheduled client', exact: true }).click()
    await expect(editor.getByLabel('First reset date')).toHaveValue('2020-01-01')
    await editor.getByRole('button', { name: 'Reset spent' }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Reset spent' }).click()
    await expect(editor).toContainText('$0.00')
    await expect(editor).toContainText('Next reset: 01/16/2030, 22:45')
    await expect(editor).not.toContainText('01/02/2030')
    await amount.clear()
    await amount.press('Tab')
    await expect(editor.locator('#api-key-spend-limit-mode')).toHaveText('Unlimited')
    await save.click()
    await expect(editor).toBeHidden()
    expect(update).toEqual({ spend_limit: null, spend_reset_policy: null })
  })

  test('key spend cycle reloads at the boundary without overwriting the opened draft or a concurrent schedule', async ({
    page,
  }) => {
    await page.clock.install({ time: new Date('2030-01-31T15:58:00Z') })
    const timeZone = 'Asia/Shanghai'
    const schedule = { type: 'monthly', day: 1, time: '00:00', timezone: timeZone }
    const next = '2030-01-31T16:00:00Z'
    const capped = {
      ...advancedKey,
      spend_limit: '30',
      spend_reset_policy: schedule,
      spend_available: '0',
      spend: { spent: '30', reset_at: '2029-12-31T16:00:00Z', next_reset_at: next },
    }
    let current = capped
    let update: unknown
    await page.route('**/api/v1/api-keys', (route) => route.fulfill({ json: { data: { items: [current], total: 1 } } }))
    await page.route('**/api/v1/spend/preview', (route) =>
      route.fulfill({ json: { data: { next_reset_at: '2030-02-28T16:00:00Z' } } }),
    )
    await page.route('**/api/v1/api-keys/key-layout', (route) => {
      update = route.request().postDataJSON()
      return route.fulfill({ json: { data: current } })
    })
    await page.goto('/api-keys/key-layout')
    const form = page.locator('form')
    await expect(form).toContainText('12/31/2029, 16:00')
    await expect(form).toContainText('Next reset: 01/31/2030, 16:00')
    await expect(form).not.toContainText('Asia/Shanghai')
    await expect(form.getByLabel('Reset time')).toHaveValue('16:00')
    const name = form.locator('#api-key-name')
    await name.fill('My draft')
    current = {
      ...capped,
      spend_available: '30',
      spend_reset_policy: { ...schedule, day: 2 },
      spend: { spent: '0', reset_at: next, next_reset_at: '2030-02-01T16:00:00Z' },
    }
    await page.clock.fastForward('02:01')
    await expect(form).toContainText('Next reset: 02/01/2030, 16:00')
    await expect(form).toContainText('$0.00')
    await expect(name).toHaveValue('My draft')
    await expect(form.getByLabel('Day of month')).toHaveValue('31')
    await form.getByRole('button', { name: 'Save API Key' }).click()
    await expect.poll(() => update).toEqual({ name: 'My draft' })
  })

  test('key spend cycle converts the first reset across midnight and only reschedules on a local edit', async ({
    page,
  }) => {
    const saved = {
      type: 'interval_days',
      days: 7,
      first_reset_date: '2030-01-01',
      time: '00:15',
      timezone: 'Asia/Shanghai',
    }
    const key = {
      ...advancedKey,
      spend_limit: '20',
      spend_available: '20',
      spend_reset_policy: saved,
      spend: { spent: '0', reset_at: null, next_reset_at: '2029-12-31T16:15:00Z' },
    }
    let preview: unknown
    let update: unknown
    await page.route('**/api/v1/api-keys', (route) => route.fulfill({ json: { data: { items: [key], total: 1 } } }))
    await page.route('**/api/v1/api-keys/key-layout', (route) => {
      if (route.request().method() === 'PATCH') update = route.request().postDataJSON()
      return route.fulfill({ json: { data: key } })
    })
    await page.route('**/api/v1/spend/preview', (route) => {
      preview = route.request().postDataJSON()
      return route.fulfill({ json: { data: { next_reset_at: '2029-12-31T17:15:00Z' } } })
    })
    await page.goto('/api-keys/key-layout')
    await expect(page.getByLabel('First reset date')).toHaveValue('2029-12-31')
    await expect(page.getByLabel('Reset time')).toHaveValue('16:15')
    await page.getByLabel('Reset time').fill('17:15')
    const edited = { ...saved, first_reset_date: '2029-12-31', time: '17:15', timezone: 'UTC' }
    await expect.poll(() => preview).toEqual(edited)
    await page.getByRole('button', { name: 'Save API Key' }).click()
    await expect.poll(() => update).toEqual({ spend_reset_policy: edited })
  })
})

const advancedKey = {
  id: 'key-layout',
  key: 'sk-layout-secret',
  name: 'Layout client',
  rpm_limit: 60,
  spend_limit: null,
  spend_available: null,
  spend_reset_policy: null,
  spend: { spent: '0', reset_at: null, next_reset_at: null },
  is_enabled: true,
  project_id: 'default',
  transparent_injection_enabled: true,
  history_recall_enabled: false,
  expires_at: null,
  created_at: '2026-08-17T00:00:00Z',
  updated_at: '2026-08-17T00:00:00Z',
}

async function mockLayoutKey(page: Page, update?: (route: Route) => Promise<void>) {
  await page.route('**/api/v1/api-keys', (route) =>
    route.fulfill({ json: { data: { items: [advancedKey], total: 1 } } }),
  )
  await page.route('**/api/v1/api-keys/key-layout', async (route) => {
    if (update) await update(route)
    else await route.fulfill({ json: { data: advancedKey } })
  })
}

const editorControlIds = (scope: Locator) =>
  scope.evaluate((root) =>
    [...root.querySelectorAll('input[id], button[role="combobox"][id], button[role="switch"][id]')]
      .map((element) => element.id)
      .filter((id) => id.startsWith('api-key-')),
  )

test('API Key direct page and Sheet share field order and semantic widths', async ({ page }) => {
  await mockLayoutKey(page)

  await page.setViewportSize({ width: 2560, height: 1440 })
  await page.goto('/api-keys/key-layout')
  const form = page.locator('form')
  await expect(form.getByLabel('Name', { exact: true })).toHaveValue('Layout client')
  await expect(page.getByRole('heading', { level: 1, name: 'Layout client' })).toBeVisible()
  const pageOrder = await editorControlIds(form)
  const box = async (selector: string) => {
    const rect = await page.locator(selector).boundingBox()
    if (!rect) throw new Error(`${selector} is not visible`)
    return rect
  }
  const rem = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize))
  // The RPM control is the 7rem input group including its unit suffix.
  const rpmGroup = await box('[data-slot="input-group"]:has(#api-key-rpm-limit)')
  expect(Math.abs(rpmGroup.width - 7 * rem)).toBeLessThanOrEqual(1)
  // Center both groups as a unit. Free text fills only the primary column.
  const formBox = (await form.boundingBox())!
  const basics = (await form.getByRole('region', { name: 'Basic information' }).boundingBox())!
  const quotas = (await form.getByRole('region', { name: 'Quotas' }).boundingBox())!
  expect(basics.width).toBeGreaterThan(quotas.width)
  expect(quotas.x).toBeGreaterThan(basics.x + basics.width)
  expect(Math.abs(quotas.y - basics.y)).toBeLessThanOrEqual(1)
  expect(Math.abs(quotas.x + quotas.width - formBox.x - formBox.width)).toBeLessThanOrEqual(1)
  expect(rpmGroup.x).toBeGreaterThanOrEqual(quotas.x)
  expect(rpmGroup.x + rpmGroup.width).toBeLessThanOrEqual(quotas.x + quotas.width + 1)
  const route = (await page.locator('.route-page').boundingBox())!
  expect(Math.abs(formBox.x - route.x - (route.x + route.width - formBox.x - formBox.width))).toBeLessThanOrEqual(1)
  const nameBox = await box('#api-key-name')
  const nameLabel = await box('label[for="api-key-name"]')
  expect(nameBox.x).toBeGreaterThan(nameLabel.x + nameLabel.width)
  expect(nameLabel.y).toBeGreaterThanOrEqual(nameBox.y)
  expect(nameLabel.y + nameLabel.height).toBeLessThanOrEqual(nameBox.y + nameBox.height + 1)
  expect(Math.abs(nameBox.x + nameBox.width - basics.x - basics.width)).toBeLessThanOrEqual(1)
  expect((await box('#api-key-expires')).width).toBeLessThanOrEqual(18 * rem + 1)
  expect((await box('#api-key-secret')).width).toBeLessThanOrEqual(basics.width + 1)

  const enabled = await box('#api-key-enabled')
  const injection = await box('#api-key-transparent-injection')
  expect(injection.y).toBeGreaterThan(enabled.y + enabled.height)
  expect(Math.abs(injection.x - enabled.x)).toBeLessThan(1)

  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/api-keys')
  await page.getByRole('button', { name: 'Layout client', exact: true }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await expect(sheet.getByRole('heading', { name: 'Edit API Key' })).toBeVisible()
  // The configuration summary that used to repeat under every title is gone.
  await expect(sheet.getByText(/Set RPM, expiry, model access/)).toHaveCount(0)
  expect(await editorControlIds(sheet)).toEqual(pageOrder)
  // 抽屉滑入时两次跨进程测量可能落在不同帧，必须在同一帧比较控件和标签。
  const offsets = await sheet.getByLabel('Name', { exact: true }).evaluate((input: HTMLInputElement) => {
    const label = input.labels?.[0]
    if (!label) throw new Error('Missing API Key name label')
    const field = input.getBoundingClientRect()
    const caption = label.getBoundingClientRect()
    return { gap: field.top - caption.bottom, left: field.left - caption.left }
  })
  expect(offsets.gap).toBeGreaterThan(0)
  expect(Math.abs(offsets.left)).toBeLessThanOrEqual(1)
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`History recall explains cross-key access without clipping (${locale}, 390px)`, async ({ page }) => {
    await mockLayoutKey(page)
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 390, height: 844 })
    await page.goto('/api-keys/key-layout')
    await expect(page.locator('html')).toHaveAttribute('lang', locale)
    const zh = locale === 'zh-CN'
    const recall = page.getByRole('switch', { name: zh ? '历史回看' : 'History recall' })
    await expect(recall).toHaveAccessibleDescription(zh ? /其他 API Key/ : /other API keys/)
    const description = page.getByText(zh ? /其他 API Key 的对话/ : /including those from other API keys/)
    await description.scrollIntoViewIfNeeded()
    await expect(description).toBeVisible()
    await expect(description).toContainText(locale === 'zh-CN' ? /[\u4e00-\u9fff]/ : /[a-zA-Z]/)
    expect(
      await description.evaluate((element) => {
        const style = getComputedStyle(element)
        const range = document.createRange()
        range.selectNodeContents(element)
        const bounds = element.getBoundingClientRect()
        let horizontallyVisible = bounds.left >= 0 && bounds.right <= window.innerWidth
        for (let parent = element.parentElement; parent; parent = parent.parentElement) {
          const parentStyle = getComputedStyle(parent)
          if (parentStyle.overflowX !== 'visible') {
            const parentBounds = parent.getBoundingClientRect()
            horizontallyVisible &&= bounds.left >= parentBounds.left - 1 && bounds.right <= parentBounds.right + 1
          }
        }
        const textFits = [...range.getClientRects()].every(
          (rect) => rect.left >= bounds.left - 1 && rect.right <= bounds.right + 1 && rect.bottom <= bounds.bottom + 1,
        )
        return (
          horizontallyVisible &&
          textFits &&
          element.scrollWidth <= element.clientWidth &&
          element.scrollHeight <= element.clientHeight &&
          style.textOverflow !== 'ellipsis' &&
          style.getPropertyValue('-webkit-line-clamp') === 'none'
        )
      }),
    ).toBe(true)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
  })
}

test('API Key Sheet keeps switch rows readable at 390px', async ({ page }) => {
  await mockLayoutKey(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/api-keys')
  await page
    .getByRole('button', { name: /Layout client/ })
    .first()
    .click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await expect(sheet.getByRole('heading', { name: 'Edit API Key' })).toBeVisible()

  const ids = ['api-key-enabled', 'api-key-transparent-injection', 'api-key-history-recall']
  // Read every row in one layout pass. Scrolling each control into view between
  // measurements changes the viewport origin and invalidates earlier y values.
  const rects = await sheet.evaluate(
    (root, controlIds) =>
      controlIds.map((id) => {
        const element = root.querySelector(`[id="${id}"]`)
        if (!(element instanceof HTMLElement)) throw new Error(`${id} is not rendered`)
        const rect = element.getBoundingClientRect()
        return { x: rect.x, y: rect.y, width: rect.width, height: rect.height }
      }),
    ids,
  )
  const sheetBox = await sheet.boundingBox()
  if (!sheetBox) throw new Error('Sheet is not visible')
  for (const [index, rect] of rects.entries()) {
    expect(rect.x + rect.width).toBeLessThanOrEqual(sheetBox.x + sheetBox.width)
    if (index > 0) expect(rect.y - rects[index - 1].y).toBeGreaterThanOrEqual(44)
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
})

test('API Key direct page locks editing and leaving while saving and keeps the draft on failure', async ({ page }) => {
  const { promise: gate, resolve: release } = Promise.withResolvers<void>()
  await mockLayoutKey(page, async (route) => {
    await gate
    await route.fulfill({ status: 500, json: { error: { message: 'Save rejected', code: 'internal_error' } } })
  })
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/api-keys/key-layout')
  const name = page.getByLabel('Name', { exact: true })
  await name.fill('Renamed on page')
  await page.getByRole('button', { name: 'Save API Key' }).click()

  await expect(name).toBeDisabled()
  await expect(page.locator('#api-key-project')).toBeDisabled()
  await expect(page.locator('#api-key-transparent-injection')).toBeDisabled()
  await expect(page.locator('#api-key-history-recall')).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Save API Key' })).toBeDisabled()
  await expect(page.getByRole('link', { name: 'Cancel' })).toHaveAttribute('aria-disabled', 'true')
  await page.locator('a[href="/admin/providers"]').first().click()
  await expect(page).toHaveURL(/\/api-keys\/key-layout$/)
  await expect(page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })).toHaveCount(0)

  release()
  await expect(name).toBeEnabled()
  await expect(name).toHaveValue('Renamed on page')
  await expect(page.getByRole('alert')).toContainText('Request failed')
  await expect(page.getByRole('alert')).not.toContainText('Save rejected')
  // The draft survived, so leaving now asks first.
  await page.locator('a[href="/admin/providers"]').first().click()
  await expect(page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })).toBeVisible()
})

test('editing a key sends the replacement only to rotate and never replays a saved patch', async ({ page }) => {
  const replacement = crypto.randomUUID()
  let current = { ...advancedKey, name: 'Before' }
  const actions: string[] = []
  await page.route('**/api/v1/api-keys', (route) => route.fulfill({ json: { data: { items: [current], total: 1 } } }))
  await page.route('**/api/v1/api-keys/key-layout', (route) => {
    actions.push(route.request().method())
    expect(route.request().postDataJSON()).toEqual({ name: 'After' })
    current = { ...current, name: 'After' }
    return route.fulfill({ json: { data: current } })
  })
  await page.route('**/api/v1/api-keys/key-layout/rotate', (route) => {
    actions.push(route.request().method())
    expect(route.request().postDataJSON()).toEqual({ key: replacement })
    return actions.length === 2
      ? route.fulfill({ status: 409, json: { code: 'conflict', message: 'Rotation rejected' } })
      : route.fulfill({ json: { data: { key: replacement } } })
  })
  await page.goto('/admin/api-keys')
  await page.getByRole('button', { name: 'Before', exact: true }).click()
  const editor = page.getByRole('dialog')
  await editor.locator('#api-key-name').fill('After')
  await editor.locator('#api-key-secret').fill(replacement)
  const save = editor.getByRole('button', { name: 'Save API Key' })
  await save.click()
  await expect(editor.getByRole('alert')).toBeVisible()
  await save.click()
  await expect(editor).toBeHidden()
  expect(actions).toEqual(['PATCH', 'POST', 'POST'])
})
