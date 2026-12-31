import { expect, type Locator } from '@playwright/test'
import { api, test } from './management-fixture'

import type {
  ApiKey,
  EffectiveProjectConfigView,
  Project,
  Provider,
  ProviderModelDetail,
  Route,
} from '../src/lib/types'
import type { RpmConfig } from '../src/lib/rpm'

test('a global template change updates inheriting projects without touching project overrides or other capabilities', async ({
  page,
  management,
}) => {
  const { id } = await api<Project>(page, '/projects', 'POST', { name: 'Independent' })
  const effective = (project: string) => api<EffectiveProjectConfigView>(page, `/projects/${project}/capabilities`)
  await api(page, `/projects/${id}/features/reversible-redaction`, 'PUT', {
    mode: 'override',
    config: { enabled: true },
  })
  const independent = await effective(id)
  expect(independent.reversible_redaction.effective.enabled).toBe(true)
  const initial = await effective('default')
  expect(initial.reversible_redaction.effective.enabled).toBe(false)

  await page.goto(management.origin + '/admin')
  await page
    .getByRole('navigation', { name: 'Primary navigation' })
    .getByRole('link', { name: 'Global defaults' })
    .click()
  const protection = page.getByRole('region', { name: 'Credential Protection' })
  await expect(protection).toContainText('1 project override')
  await expect(protection.getByRole('status')).toHaveText('Disabled')
  await protection.getByRole('link', { name: 'Configure' }).click()
  const toggle = page.getByRole('switch', { name: 'Enable credential protection' })
  await toggle.click()
  await expect(toggle).toBeChecked()
  await page.getByRole('navigation', { name: 'Breadcrumb' }).getByRole('link', { name: 'Global defaults' }).click()
  await expect(protection.getByRole('status')).toHaveText('Enabled')
  await page.reload()
  await expect(protection).toContainText('1 project override')
  await expect(protection.getByRole('status')).toHaveText('Enabled')
  const inherited = await effective('default')
  expect(inherited.reversible_redaction).toMatchObject({ mode: 'inherit', effective: { enabled: true } })
  expect(inherited.web_search).toEqual(initial.web_search)
  expect(inherited.media_generation).toEqual(initial.media_generation)
  expect(inherited.media_understanding).toEqual(initial.media_understanding)
  expect((await effective(id)).reversible_redaction).toMatchObject({
    mode: 'override',
    override: independent.reversible_redaction.override,
    effective: independent.reversible_redaction.effective,
  })
})

test('general settings only offer removal of existing personal limits', async ({ page, management }) => {
  const section = page.locator('#user-limits')
  const spend = '/user-quota/spend'
  const rpm = '/user-quota/rpm'
  await Promise.all([
    page.waitForResponse((response) => response.url().endsWith(spend) && response.ok()),
    page.waitForResponse((response) => response.url().endsWith(rpm) && response.ok()),
    page.goto(management.origin + '/admin/settings?view=general'),
  ])
  await expect(page.locator('#currency')).toBeVisible()
  await expect(section).toHaveCount(0)
  await expect(page.getByText(/^(User quota|Personal request rate)$/)).toHaveCount(0)

  await api(page, rpm, 'PUT', { rpm_limit: 27 })
  await api(page, spend, 'PUT', { spend_limit: '0.75' })
  await page.reload()
  await expect(section).toContainText('27 RPM')
  await expect(section).toContainText('$0.75')
  await expect(section.getByRole('button', { name: /^Remove personal/ })).toHaveCount(2)
  await expect(section.getByRole('button', { name: /^(Edit|Reset)/ })).toHaveCount(0)
  await section.getByRole('button', { name: 'Remove personal RPM limit' }).click()
  const dialog = page.getByRole('alertdialog')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  expect(await api(page, rpm)).toEqual({ rpm_limit: 27 })

  await page.evaluate(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.setViewportSize({ width: 390, height: 780 })
  await page.reload()
  await section.getByRole('button', { name: '解除个人 RPM 上限' }).click()
  await dialog.getByRole('button', { name: '解除限制' }).click()
  await expect(section).not.toContainText('27 RPM')
  expect(await api(page, rpm)).toEqual({ rpm_limit: null })
  await expect(section).toContainText('$0.75')
  expect(await api(page, spend)).toMatchObject({ spend_limit: '0.75' })
})

test('real management persists root and destination RPM limits and queue settings in both locales', async ({
  page,
  management,
}) => {
  const goto = (path: string) => page.goto(management.origin + path)

  const provider = await api<Provider>(page, '/providers', 'POST', {
    name: 'Local RPM service',
    source: {
      type: 'custom',
      vendor: 'openai-compatible',
      channel: 'default',
      protocol: 'openai-compatible',
      base_url: `${management.origin}/local-upstream/v1`,
    },
    credential: { type: 'api_key', value: 'local-test-secret' },
    proxy_mode: 'none',
  })
  await api(page, `/providers/${provider.id}/models`, 'POST', {
    model_id: 'rpm-upstream',
    metadata: {
      id: 'rpm-upstream',
      name: 'RPM upstream',
      description: 'Preserve this description',
      limit: { context: 200000 },
      modalities: { input: ['text', 'image', 'binary'], output: ['text'] },
      reasoning_efforts: ['low', 'high', 'future'],
      cost: { input: 0.25, output: 1, cache_read: 0.025 },
    },
    template_id: null,
  })
  await api<Route>(page, '/models', 'POST', {
    model_id: 'rpm-browser-model',
    purpose: 'inference',
    targets: [
      {
        backend_kind: 'provider',
        provider_id: provider.id,
        model: 'rpm-upstream',
        enabled: true,
        priority: 1,
        thinking_level_map: ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'].map((level) => ({
          level,
          control: { type: 'hidden' },
          source: 'overridden',
        })),
      },
    ],
  })
  const key = await api<ApiKey>(page, '/api-keys', 'POST', {
    name: 'RPM browser key',
    transparent_injection_enabled: false,
  })
  const editor = page.locator('[data-slot="sheet-content"]')
  const openKey = async () => {
    await goto('/api-keys')
    await page.getByRole('button', { name: key.name, exact: true }).click()
    await expect(page.locator('#api-key-rpm-limit')).toBeVisible()
  }
  await openKey()
  const keyLimit = page.locator('#api-key-rpm-limit')
  await expect(keyLimit).toHaveAttribute('placeholder', 'Unlimited')
  await expect(editor.getByLabel(/RPM/)).toBeVisible()
  await keyLimit.fill('7')
  await editor.getByRole('button', { name: 'Save API key', exact: true }).click()
  await expect(editor).toBeHidden()
  expect((await api<{ items: ApiKey[] }>(page, '/api-keys')).items.find((item) => item.id === key.id)?.rpm_limit).toBe(
    7,
  )
  await openKey()
  await expect(keyLimit).toHaveValue('7')
  await keyLimit.fill('')
  await editor.getByRole('button', { name: 'Save API key', exact: true }).click()
  await expect(editor).toBeHidden()
  expect(
    (await api<{ items: ApiKey[] }>(page, '/api-keys')).items.find((item) => item.id === key.id)?.rpm_limit,
  ).toBeNull()
  await openKey()
  await expect(keyLimit).toHaveValue('')
  await page.setViewportSize({ width: 390, height: 844 })
  expect(await editor.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
  await editor.getByRole('button', { name: 'Cancel', exact: true }).click()
  await page.setViewportSize({ width: 1280, height: 800 })

  const readRpm = async () =>
    (await api<{ setting: { value: RpmConfig } }>(page, '/settings/rpm_admission')).setting.value
  await goto('/settings?view=advanced')
  // 队列设置以只读摘要呈现，编辑在 Sheet 中显式保存。
  const queue = page.locator('section[aria-labelledby="rpm-wait-title"]')
  const openQueue = async () => {
    await queue.getByRole('button', { name: 'Edit', exact: true }).click()
    const sheet = page.locator('[data-slot="sheet-content"]')
    await expect(sheet.getByRole('heading', { name: 'Rate-limit queueing (RPM)' })).toBeVisible()
    return sheet
  }
  const saveQueueSettings = async (sheet: Locator) => {
    const [response] = await Promise.all([
      page.waitForResponse(
        (response) =>
          new URL(response.url()).pathname === '/api/v1/settings/rpm_admission' &&
          response.request().method() === 'PUT',
      ),
      sheet.getByRole('button', { name: 'Save settings', exact: true }).click(),
    ])
    expect(response.ok()).toBe(true)
    await expect(sheet).toBeHidden()
  }
  let queueSheet = await openQueue()
  const before = await api<{ revision: number; setting: { key: string; value: RpmConfig } }>(
    page,
    '/settings/rpm_admission',
  )
  await queueSheet.locator('#rpm-preferred-wait').fill('1500')
  before.setting.value.queue_capacity = 77
  await api(page, '/settings/rpm_admission', 'PUT', before)
  const readback = page.waitForResponse(
    (response) => response.request().method() === 'GET' && response.url().endsWith('/settings/rpm_admission'),
  )
  const conflict = page.waitForResponse(
    (response) => response.request().method() === 'PUT' && response.url().endsWith('/settings/rpm_admission'),
  )
  await queueSheet.getByRole('button', { name: 'Save settings', exact: true }).click()
  expect((await conflict).status()).toBe(409)
  expect((await readback).ok()).toBe(true)
  await expect(queueSheet.locator('#rpm-preferred-wait')).toHaveValue('1500')
  expect((await readRpm()).queue_capacity).toBe(77)
  await page.reload()
  queueSheet = await openQueue()
  await expect(queueSheet.locator('#rpm-queue-capacity')).toHaveValue('77')
  await queueSheet.locator('#rpm-preferred-wait').fill('1500')
  await queueSheet.locator('#rpm-total-wait').fill('9000')
  await queueSheet.locator('#rpm-queue-capacity').fill('16')
  await saveQueueSettings(queueSheet)
  expect(await readRpm()).toMatchObject({ preferred_wait_ms: 1500, total_wait_ms: 9000, queue_capacity: 16 })
  await page.reload()
  await expect(queue).toContainText(/1,?500 ms/)
  await expect(queue).toContainText(/9,?000 ms/)
  await expect(queue).not.toContainText('(ms)')
  await expect(queue).toContainText('16')
  await page.screenshot({ path: test.info().outputPath('rpm-queue-en.png'), fullPage: true })

  const catalogUrl = `/admin/providers/${encodeURIComponent(provider.id)}?view=models`
  const rpmTrigger = page
    .locator('.route-desktop-table')
    .getByRole('button', { name: /^Request limit for rpm-upstream:/ })
  const rpmDialog = page.getByRole('dialog')
  const readDestination = async () =>
    (await readRpm()).destinations.find((item) => item.provider_id === provider.id && item.model === 'rpm-upstream')
  const saveDestination = async () => {
    await rpmDialog.getByRole('button', { name: 'Save limit', exact: true }).click()
    await expect(rpmDialog).toBeHidden()
  }
  await goto(catalogUrl)
  await expect(rpmTrigger).toHaveAccessibleName('Request limit for rpm-upstream: Unlimited')
  await rpmTrigger.click()
  await expect(
    rpmDialog.getByText(
      'Requests to this upstream model count together, including retries. The provider limit also applies.',
    ),
  ).toBeVisible()
  const limitInput = rpmDialog.getByLabel('Model limit', { exact: true })
  await limitInput.fill('0')
  await expect(limitInput).toHaveAttribute('aria-invalid', 'true')
  await expect(limitInput).toHaveAccessibleDescription(/Enter a positive whole number or leave blank\./)
  await limitInput.fill('30')
  await saveDestination()
  expect(await readDestination()).toEqual({ provider_id: provider.id, model: 'rpm-upstream', rpm_limit: 30 })
  await expect(rpmTrigger).toHaveAccessibleName('Request limit for rpm-upstream: 30 RPM')
  await page.reload()
  await expect(rpmTrigger).toHaveAccessibleName('Request limit for rpm-upstream: 30 RPM')
  await goto('/settings?view=advanced')
  queueSheet = await openQueue()
  await expect(queueSheet).toContainText('Destination limits: 1.')
  await queueSheet.locator('#rpm-total-wait').fill('10000')
  await saveQueueSettings(queueSheet)
  expect(await readDestination()).toEqual({ provider_id: provider.id, model: 'rpm-upstream', rpm_limit: 30 })
  await goto(catalogUrl)
  await rpmTrigger.click()
  await expect(rpmDialog.getByLabel('Model limit', { exact: true })).toHaveValue('30')
  await rpmDialog.getByLabel('Model limit', { exact: true }).fill('')
  await saveDestination()
  expect(await readDestination()).toBeUndefined()
  await page.reload()
  await expect(rpmTrigger).toHaveAccessibleName('Request limit for rpm-upstream: Unlimited')
  expect(await readRpm()).toMatchObject({ preferred_wait_ms: 1500, total_wait_ms: 10000, queue_capacity: 16 })

  const readModel = () => api<ProviderModelDetail>(page, `/providers/${provider.id}/model?model_id=rpm-upstream`)
  const initialMetadata = (await readModel()).metadata
  const table = page.locator('.route-desktop-table')
  const contextTrigger = table.getByRole('button', { name: 'Context tokens rpm-upstream', exact: true })
  // 推理强度下拉是嵌套的 popover，不能被当成单元格编辑器本身。
  const cellEditor = page
    .locator('[data-slot="popover-content"]')
    .filter({ has: page.getByRole('button', { name: 'Cancel', exact: true }) })
  await contextTrigger.click()
  await cellEditor.getByRole('spinbutton', { name: 'Context tokens', exact: true }).fill('256000')
  const concurrent = await readModel()
  await api(page, `/providers/${provider.id}/model`, 'PATCH', {
    model_id: 'rpm-upstream',
    changes: { description: 'Changed by another administrator' },
    revision: concurrent.revision,
  })
  await cellEditor.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(cellEditor.getByRole('alert')).toBeVisible()
  await expect(cellEditor.getByRole('spinbutton', { name: 'Context tokens', exact: true })).toHaveValue('256000')
  expect((await readModel()).metadata.limit?.context).toBe(200000)
  expect((await readModel()).metadata.description).toBe('Changed by another administrator')
  await cellEditor.getByRole('button', { name: 'Cancel', exact: true }).click()
  await contextTrigger.click()
  await cellEditor.getByRole('spinbutton', { name: 'Context tokens', exact: true }).fill('256000')
  await cellEditor.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(cellEditor).toBeHidden()
  expect((await readModel()).metadata).toEqual({
    ...initialMetadata,
    description: 'Changed by another administrator',
    limit: { context: 256000 },
  })
  await expect(page).toHaveURL(`${management.origin}${catalogUrl}`)
  await table.getByRole('button', { name: 'Modalities rpm-upstream', exact: true }).click()
  await cellEditor.getByRole('combobox', { name: 'Supported output types', exact: true }).click()
  await page.getByRole('option', { name: 'Image', exact: true }).click()
  await page.keyboard.press('Escape')
  await cellEditor.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(cellEditor).toBeHidden()
  expect((await readModel()).metadata.modalities).toEqual({
    input: ['text', 'image', 'binary'],
    output: ['text', 'image'],
  })
  await table.getByRole('button', { name: 'Reasoning effort rpm-upstream', exact: true }).click()
  await cellEditor.getByRole('combobox', { name: 'Reasoning effort', exact: true }).click()
  await page.getByRole('combobox', { name: 'Search or enter a custom effort', exact: true }).fill('custom-effort')
  await page.keyboard.press('Enter')
  await page.keyboard.press('Escape')
  await cellEditor.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(cellEditor).toBeHidden()
  expect((await readModel()).metadata.reasoning_efforts).toEqual(['low', 'high', 'future', 'custom-effort'])
  expect((await readModel()).metadata.cost).toEqual(initialMetadata.cost)
  await table.getByRole('button', { name: 'Availability when adding models rpm-upstream', exact: true }).click()
  await cellEditor.getByRole('combobox', { name: 'Availability when adding models', exact: true }).click()
  await page.getByRole('option', { name: 'Always allow', exact: true }).click()
  await expect(cellEditor).toBeHidden()
  expect((await readModel()).selection_policy).toBe('force_enabled')

  await goto(`${catalogUrl}&model=rpm-upstream`)
  const detailRpm = page.getByRole('spinbutton', { name: 'Model limit', exact: true })
  await detailRpm.fill('21')
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(async () => (await readDestination())?.rpm_limit).toBe(21)
  expect(await readRpm()).toMatchObject({ preferred_wait_ms: 1500, total_wait_ms: 10000, queue_capacity: 16 })
  await page.reload()
  await expect(detailRpm).toHaveValue('21')
  await detailRpm.fill('')
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(readDestination).toBeUndefined()

  // Switch through the same persisted local preference used by the app.
  await page.evaluate(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.setViewportSize({ width: 390, height: 844 })
  await goto('/api-keys')
  await page.locator('.route-mobile-list').getByText(key.name, { exact: true }).click()
  await expect(keyLimit).toBeVisible()
  await expect(keyLimit).toHaveValue('')
  await expect(keyLimit).toHaveAttribute('placeholder', '不限')
  await expect(editor.getByLabel(/RPM/)).toBeVisible()
  expect(await editor.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
  await editor.getByRole('button', { name: '取消', exact: true }).click()
  await goto(catalogUrl)
  const mobileRpmTrigger = page
    .locator('.route-mobile-list')
    .getByRole('button', { name: /^rpm-upstream 的请求上限：/ })
  await expect(mobileRpmTrigger).toHaveAccessibleName('rpm-upstream 的请求上限：不限')
  await mobileRpmTrigger.click()
  const mobileLimit = rpmDialog.getByLabel('单模型上限', { exact: true })
  await expect(mobileLimit).toHaveAttribute('placeholder', '不限')
  await mobileLimit.fill('18')
  await rpmDialog.getByRole('button', { name: '保存限额', exact: true }).click()
  await expect(rpmDialog).toBeHidden()
  await page.reload()
  await expect(mobileRpmTrigger).toHaveAccessibleName('rpm-upstream 的请求上限：18 RPM')
  await mobileRpmTrigger.click()
  await expect(mobileLimit).toHaveValue('18')
  await mobileLimit.fill('')
  await rpmDialog.getByRole('button', { name: '保存限额', exact: true }).click()
  await expect(rpmDialog).toBeHidden()
  expect(await readDestination()).toBeUndefined()
  await goto('/settings?view=advanced')
  await expect(queue).toContainText('16')
  await queue.getByRole('button', { name: '编辑', exact: true }).click()
  const zhQueueSheet = page.locator('[data-slot="sheet-content"]')
  await expect(zhQueueSheet.getByRole('heading', { name: '限速排队（RPM）' })).toBeVisible()
  await zhQueueSheet.locator('#rpm-queue-capacity').fill('24')
  const [zhQueueResponse] = await Promise.all([
    page.waitForResponse(
      (response) =>
        new URL(response.url()).pathname === '/api/v1/settings/rpm_admission' && response.request().method() === 'PUT',
    ),
    zhQueueSheet.getByRole('button', { name: '保存设置', exact: true }).click(),
  ])
  expect(zhQueueResponse.ok()).toBe(true)
  await expect(zhQueueSheet).toBeHidden()
  await page.reload()
  await expect(queue).toContainText('24')
  expect((await readRpm()).queue_capacity).toBe(24)
  expect(await queue.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
  await page.screenshot({ path: test.info().outputPath('rpm-queue-zh-CN.png'), fullPage: true })
})
