import { settingResponse } from './prepare-app'
import { expect, test, type Page } from '@playwright/test'

import type {
  CredentialDiscoveryPage,
  CredentialRuleCatalog,
  MediaUnderstandingConfigView,
  MediaUnderstandingKindConfig,
  UpdateMediaUnderstandingConfig,
} from '../src/lib/types'
import { defaultImageCompressionSettings, prepareApp } from './prepare-app'

const disabledAudio: MediaUnderstandingKindConfig & { revision: number } = {
  revision: 1,
  mode: 'native_inference',
  eligible_text_models: [],
  eligible_stt_routes: [],
  enabled: false,
  model_id: null,
  thinking_level: null,
  state: 'disabled',
  eligible_models: [],
}

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

test('file settings save switches immediately and keep an unsaved address draft across a failed save', async ({
  page,
}) => {
  let saved = {
    client_base_url: 'https://client.example:8443/prefix',
    external_signed_downloads: false,
    file_public_base_url: null as string | null,
    image_compression: { ...defaultImageCompressionSettings, enabled: false },
    s3: null,
  }
  let rejectSave = false
  const writes: (typeof saved)[] = []
  await page.route('**/api/v1/settings/artifact_settings', async (route) => {
    if (route.request().method() === 'PUT') {
      if (rejectSave) return route.fulfill({ status: 503, json: { error: 'File settings unavailable' } })
      saved = route.request().postDataJSON().setting.value
      writes.push(saved)
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.goto('/settings?view=data')
  const section = page.locator('#artifacts')
  const client = page.locator('#artifact-client-base-url')
  const compression = page.locator('#artifact-image-compression')

  // Typing alone writes nothing; the switch beside it saves on its own and leaves the draft untouched.
  await client.fill('https://edited.example:9443/deployment')
  expect(writes).toHaveLength(0)
  await compression.click()
  await expect(compression).toBeChecked()
  await expect.poll(() => writes.length).toBe(1)
  expect(saved.image_compression.enabled).toBe(true)
  expect(saved.client_base_url).toBe('https://client.example:8443/prefix')
  expect(saved).not.toHaveProperty('upload_prompt_injection')
  await expect(client).toHaveValue('https://edited.example:9443/deployment')

  // A failed switch returns to the confirmed value and offers a retry; the address draft survives.
  rejectSave = true
  await compression.click()
  await expect(section.getByRole('alert').filter({ hasText: 'Request failed' })).toBeVisible()
  await expect(compression).toBeChecked()
  expect(saved.image_compression.enabled).toBe(true)
  await expect(client).toHaveValue('https://edited.example:9443/deployment')

  // The address saves only on Enter or Save, and keeps the draft when the save fails.
  await client.press('Enter')
  await expect(section.locator('p[role="alert"]')).toContainText('Request failed')
  await expect(client).toHaveValue('https://edited.example:9443/deployment')
  rejectSave = false
  await section.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(client).toHaveValue('https://edited.example:9443/deployment')
  await expect.poll(() => saved.client_base_url).toBe('https://edited.example:9443/deployment')
  expect(saved.image_compression.enabled).toBe(true)
  await page.reload()
  await expect(client).toHaveValue('https://edited.example:9443/deployment')
  await expect(compression).toBeChecked()
})

test('file edits merge in order, isolate failures and do not block unrelated settings', async ({ page }) => {
  let saved = {
    client_base_url: 'https://original.example',
    external_signed_downloads: true,
    file_public_base_url: 'https://downloads.example',
    s3: null,
    image_compression: { ...defaultImageCompressionSettings },
  }
  const writes: (typeof saved)[] = []
  const first = Promise.withResolvers<void>()
  const failure = Promise.withResolvers<void>()
  await page.route('**/api/v1/settings/artifact_settings', async (route) => {
    if (route.request().method() === 'PUT') {
      const value = route.request().postDataJSON().setting.value as typeof saved
      writes.push(value)
      if (writes.length === 1) await first.promise
      else if (writes.length === 3) {
        await failure.promise
        return route.fulfill({
          status: 503,
          json: { code: 'unavailable', message: 'Compression setting unavailable', commit_state: 'none' },
        })
      }
      saved = value
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.route('**/api/v1/settings/log_retention_days', (route) =>
    route.fulfill({ json: { data: settingResponse(route, 7) } }),
  )
  await page.goto('/settings?view=data')
  const client = page.locator('#artifact-client-base-url')
  const external = page.locator('#artifact-external-downloads')
  const compression = page.locator('#artifact-image-compression')
  const retention = page.locator('#log-retention')
  await client.fill('https://edited.example')
  await external.click()
  await expect.poll(() => writes.length).toBe(1)
  await compression.click()
  await expect(compression).toBeDisabled()
  await expect(external).toBeDisabled()
  await retention.fill('30')
  await retention.press('Enter')
  await expect(page.locator('#logs').getByRole('status')).toContainText('Saved')
  expect(writes).toHaveLength(1)
  first.resolve()
  await expect(compression).toBeEnabled()
  await expect(compression).not.toBeChecked()
  await expect(external).not.toBeChecked()
  await expect(client).toHaveValue('https://edited.example')
  expect(writes[1]).toMatchObject({
    client_base_url: 'https://original.example',
    external_signed_downloads: false,
    image_compression: { enabled: false },
  })

  await compression.click()
  await expect.poll(() => writes.length).toBe(3)
  await client.press('Enter')
  await expect(client).toBeDisabled()
  await page.getByRole('navigation', { name: 'Settings sections' }).getByRole('link', { name: 'Network' }).click()
  await expect(page).toHaveURL(/view=data$/)
  await expect(discardDialog(page)).toHaveCount(0)
  failure.resolve()
  await expect(client).toBeEnabled()
  await expect(compression).toHaveAccessibleDescription(/Request failed/)
  await expect(compression).not.toBeChecked()
  expect(writes[3]).toMatchObject({
    client_base_url: 'https://edited.example',
    external_signed_downloads: false,
    image_compression: { enabled: false },
  })
  await external.click()
  await page.getByRole('dialog').getByRole('button', { name: 'Enable external signed downloads' }).click()
  await expect(external).toBeChecked()
  await expect(compression).toHaveAccessibleDescription(/Request failed/)
  await compression.click()
  await expect(compression).toBeChecked()
  await expect(compression).not.toHaveAccessibleDescription(/Request failed/)
  await page.reload()
  await expect(client).toHaveValue('https://edited.example')
  await expect(compression).toBeChecked()
  await expect(external).toBeChecked()
})

test('external signed downloads and S3 storage take effect only after their sheet is saved', async ({ page }) => {
  let saved = {
    client_base_url: 'https://client.example/prefix',
    external_signed_downloads: false,
    file_public_base_url: null as string | null,
    s3: null as null | Record<string, unknown>,
  }
  const writes: (typeof saved)[] = []
  await page.route('**/api/v1/settings/artifact_settings', async (route) => {
    if (route.request().method() === 'PUT') {
      saved = route.request().postDataJSON().setting.value
      writes.push(saved)
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.goto('/settings?view=data')
  const external = page.locator('#artifact-external-downloads')
  const sheet = page.getByRole('dialog')

  // Cancelling the sheet keeps the original value and writes nothing.
  await external.click()
  await expect(sheet.getByLabel('File public access address')).toHaveValue('https://client.example/prefix')
  await sheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(sheet).toHaveCount(0)
  await expect(external).not.toBeChecked()
  expect(writes).toHaveLength(0)

  // Choosing S3 opens its sheet; the storage stays internal until the fields are saved.
  await page.locator('#artifact-storage').getByRole('radio', { name: 'External S3', exact: true }).click()
  await sheet.getByLabel('S3 endpoint').fill('https://objects.example/storage')
  await sheet.getByLabel('S3 region').fill('local-region')
  await sheet.getByLabel('S3 bucket').fill('private-files')
  await sheet.getByLabel('S3 access key ID').fill('fixture-access')
  await expect(sheet.locator('#artifact-s3-secret_access_key')).toHaveAttribute('type', 'password')
  await sheet.locator('#artifact-s3-secret_access_key').fill('fixture-secret')
  await sheet.getByLabel('Credentials expire at (optional)').fill('2031-05-06T07:08')
  expect(writes).toHaveLength(0)
  await sheet.getByRole('button', { name: 'Save file settings', exact: true }).click()
  await expect(sheet).toHaveCount(0)
  expect(writes).toHaveLength(1)
  expect(saved.s3).toMatchObject({
    endpoint: 'https://objects.example/storage',
    bucket: 'private-files',
    access_key_id: 'fixture-access',
    secret_access_key: 'fixture-secret',
    credentials_expires_at: new Date('2031-05-06T07:08').getTime(),
  })
  expect(saved.external_signed_downloads).toBe(false)

  await page.reload()
  await expect(
    page.locator('#artifact-storage').getByRole('radio', { name: 'External S3', exact: true }),
  ).toHaveAttribute('aria-checked', 'true')
  await expect(external).not.toBeChecked()
  await external.click()
  await expect(sheet.getByLabel('File public access address')).toHaveValue('https://objects.example/storage')
  await sheet.getByLabel('File public access address').fill('https://downloads.example/objects')
  await sheet.getByRole('button', { name: 'Enable external signed downloads', exact: true }).click()
  await expect(sheet).toHaveCount(0)
  await expect(external).toBeChecked()
  expect(saved).toMatchObject({
    external_signed_downloads: true,
    file_public_base_url: 'https://downloads.example/objects',
  })
  await page.reload()
  await expect(external).toBeChecked()
})

test('inline image compression defaults to enabled, toggles immediately, and saves policy changes from its sheet', async ({
  page,
}) => {
  let saved = {
    client_base_url: 'https://client.example/prefix',
    external_signed_downloads: false,
    file_public_base_url: null as string | null,
    s3: null,
    image_compression: { ...defaultImageCompressionSettings },
  }
  const writes: (typeof saved)[] = []
  await page.route('**/api/v1/settings/artifact_settings', async (route) => {
    if (route.request().method() === 'PUT') {
      saved = route.request().postDataJSON().setting.value
      writes.push(saved)
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })

  await page.goto('/settings?view=data')
  const section = page.locator('#artifacts')
  const toggle = page.locator('#artifact-image-compression')
  const editPolicy = section.getByRole('button', { name: /^Edit.*Compression policy/ })

  // Enabled by default with active policy summary.
  await expect(toggle).toBeChecked()
  await expect(section).toContainText('Tool images and older images in oversized requests')
  await expect(section).toContainText('1568 px · Q80 · 24 → 16 MiB')

  // Disabling saves immediately and hides the nested policy row while keeping thresholds intact.
  await toggle.click()
  await expect(toggle).not.toBeChecked()
  await expect.poll(() => writes.length).toBe(1)
  expect(saved.image_compression).toEqual({ ...defaultImageCompressionSettings, enabled: false })
  await expect(editPolicy).toHaveCount(0)

  // Re-enabling restores the nested policy row immediately.
  await toggle.click()
  await expect(toggle).toBeChecked()
  await expect.poll(() => writes.length).toBe(2)
  expect(saved.image_compression.enabled).toBe(true)
  await expect(editPolicy).toBeVisible()

  // Open the compression sheet and inspect initial defaults.
  await editPolicy.click()
  const sheet = page.getByRole('dialog', { name: 'Inline image compression' })
  await expect(sheet).toBeVisible()
  await expect(sheet.locator('#artifact-image-compression-tool-results')).toBeChecked()
  await expect(sheet.locator('#artifact-image-compression-budget-watermark')).toBeChecked()
  await expect(sheet.locator('#artifact-image-compression-max-edge')).toHaveValue('1568')
  await expect(sheet.locator('#artifact-image-compression-jpeg-quality')).toHaveValue('80')
  await expect(sheet.locator('#artifact-image-compression-min-source')).toHaveValue('256')
  await expect(sheet.locator('#artifact-image-compression-trigger-budget')).toHaveValue('24')
  await expect(sheet.locator('#artifact-image-compression-target-budget')).toHaveValue('16')
  await expect(sheet.locator('#artifact-image-compression-keep-recent-turns')).toHaveValue('2')

  const saveButton = sheet.getByRole('button', { name: 'Save file settings', exact: true })

  // Target budget exceeding trigger budget blocks submission locally with an inline error.
  await sheet.locator('#artifact-image-compression-target-budget').fill('30')
  await expect(sheet.locator('#artifact-image-compression-target-budget-error')).toBeVisible()
  await expect(saveButton).toBeDisabled()
  expect(writes).toHaveLength(2)

  // Edit strategies and thresholds and persist via PUT.
  await sheet.locator('#artifact-image-compression-tool-results').click()
  await sheet.locator('#artifact-image-compression-max-edge').fill('1280')
  await sheet.locator('#artifact-image-compression-jpeg-quality').fill('75')
  await sheet.locator('#artifact-image-compression-min-source').fill('512')
  await sheet.locator('#artifact-image-compression-trigger-budget').fill('32')
  await sheet.locator('#artifact-image-compression-target-budget').fill('20')
  await sheet.locator('#artifact-image-compression-keep-recent-turns').fill('3')
  await expect(saveButton).toBeEnabled()
  await saveButton.click()
  await expect(sheet).toHaveCount(0)
  await expect.poll(() => writes.length).toBe(3)
  expect(saved.image_compression).toEqual({
    enabled: true,
    tool_results_static: false,
    budget_watermark: true,
    min_source_bytes: 512 * 1024,
    max_edge: 1280,
    jpeg_quality: 75,
    trigger_total_bytes: 32 * 1024 * 1024,
    target_total_bytes: 20 * 1024 * 1024,
    keep_recent_turns: 3,
  })
  await expect(section).toContainText('Only older images in oversized requests')
  await expect(section).toContainText('1280 px · Q75 · 32 → 20 MiB')

  // Persisted values survive reload.
  await page.reload()
  await expect(toggle).toBeChecked()
  await expect(section).toContainText('Only older images in oversized requests')
  await expect(section).toContainText('1280 px · Q75 · 32 → 20 MiB')

  // Narrow viewport (320px) stays overflow-free for both the section and open sheet.
  await page.setViewportSize({ width: 320, height: 900 })
  await expect(toggle).toBeVisible()
  await expect(editPolicy).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)

  await editPolicy.click()
  await expect(sheet).toBeVisible()
  await expect(sheet.locator('#artifact-image-compression-max-edge')).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)

  // Turning off budget compaction hides the budget fields and updates the summary after save.
  await sheet.locator('#artifact-image-compression-budget-watermark').click()
  await expect(sheet.locator('#artifact-image-compression-trigger-budget')).toHaveCount(0)
  await sheet.locator('#artifact-image-compression-tool-results').click()
  await saveButton.click()
  await expect(sheet).toHaveCount(0)
  await expect.poll(() => writes.length).toBe(4)
  expect(saved.image_compression.budget_watermark).toBe(false)
  expect(saved.image_compression.tool_results_static).toBe(true)
  await expect(section).toContainText('Tool result images only')
  await expect(section).toContainText('1280 px · Q75')
})

for (const locale of ['en-US', 'zh-CN']) {
  test(`file settings recover loading failures without showing disabled defaults (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    let failed = true
    await page.route('**/api/v1/settings/artifact_settings', (route) =>
      route.fulfill(
        failed
          ? { status: 503, json: { error: 'File baseline unavailable' } }
          : {
              json: {
                data: settingResponse(route, {
                  client_base_url: 'https://saved.example/path',
                  external_signed_downloads: false,
                  file_public_base_url: null,
                  upload_prompt_injection: true,
                  s3: null,
                }),
              },
            },
      ),
    )
    await page.goto('/settings?view=data')
    await expect(page.locator('#artifacts').getByRole('alert')).toBeVisible()
    await expect(page.locator('#artifact-client-base-url')).toHaveCount(0)
    failed = false
    await page.locator('#artifacts').getByRole('button').click()
    await expect(page.locator('#artifact-client-base-url')).toHaveValue('https://saved.example/path')
    await expect(page.locator('#artifact-upload-injection')).toHaveCount(0)
    await expect(page.locator('#artifacts')).toContainText(
      locale === 'zh-CN' ? '自动开放高级功能' : 'Automatically expose advanced features',
    )
    await expect(page.locator('#artifacts')).toContainText(
      locale === 'zh-CN' ? '即使升级前已关闭上传辅助' : 'even if upload assistance was off before upgrading',
    )
    await page.setViewportSize({ width: 320, height: 900 })
    await expect(page.locator('#artifact-client-base-url')).toBeVisible()
    await expect(page.locator('#artifact-client-base-url')).toBeInViewport()
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  })
}

test('inline settings commit only on Enter or Save, revert on Escape, and keep the draft after an error', async ({
  page,
}) => {
  let saved = '7'
  let reject = false
  const writes: string[] = []
  await page.route('**/api/v1/settings/log_retention_days', async (route) => {
    if (route.request().method() === 'PUT') {
      const value = String(route.request().postDataJSON().setting.value)
      writes.push(value)
      if (reject) return route.fulfill({ status: 503, json: { error: 'Retention storage unavailable' } })
      saved = value
      return route.fulfill({ json: { data: settingResponse(route) } })
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.goto('/settings?view=data')
  const retention = page.getByRole('spinbutton', { name: 'Retention period (days)', exact: true })
  const section = page.locator('#logs')
  const save = section.getByRole('button', { name: 'Save', exact: true })
  const cancel = section.getByRole('button', { name: 'Cancel', exact: true })
  await expect(retention).toHaveValue('7')
  await expect(save).toHaveCount(0)
  await expect(section).toContainText('History for all projects is kept for at least this many days after its last use')
  await expect(section).toContainText('Saving starts a cleanup right away')

  // Blur never commits: the draft stays, the row offers Save and Cancel, nothing is written.
  await retention.fill('30')
  await page.locator('h1').click()
  await expect(retention).toHaveValue('30')
  await expect(save).toBeVisible()
  await expect(cancel).toBeVisible()
  expect(writes).toEqual([])

  // Escape restores the saved value and removes the actions.
  await retention.press('Escape')
  await expect(retention).toHaveValue('7')
  await expect(save).toHaveCount(0)
  expect(writes).toEqual([])

  // A failed save keeps the draft and the actions and explains why.
  reject = true
  await retention.fill('30')
  await retention.press('Enter')
  await expect(section.getByRole('alert')).toContainText('Request failed')
  await expect(retention).toHaveValue('30')
  await expect(save).toBeEnabled()
  expect(saved).toBe('7')

  // Enter saves, shows the signal, and the value becomes the new baseline.
  reject = false
  await retention.press('Enter')
  await expect(section.getByRole('status').filter({ hasText: 'Saved' })).toBeVisible()
  await expect(save).toHaveCount(0)
  expect(saved).toBe('30')
  expect(writes).toEqual(['30', '30'])
  await page.reload()
  await expect(retention).toHaveValue('30')

  // The Save button commits as well, and Cancel reverts.
  await retention.fill('45')
  await save.click()
  await expect.poll(() => saved).toBe('45')
  await retention.fill('60')
  await cancel.click()
  await expect(retention).toHaveValue('45')

  // A value outside 1–365 is rejected locally without a request.
  const before = writes.length
  for (const invalid of ['400', '0']) {
    await retention.fill(invalid)
    await retention.press('Enter')
    await expect(section.getByRole('alert')).toBeVisible()
    expect(writes).toHaveLength(before)
  }
})

test('setup prefills its entry and preserves an edited complete client address after failure', async ({ page }) => {
  let completed = false
  let rejectSave = true
  await page.route('**/api/v1/auth/state', (route) =>
    route.fulfill({
      json: {
        mode: completed ? 'server' : 'setup',
        authenticated: false,
        setup_authorized: !completed,
        database_configured: !completed,
        username: null,
      },
    }),
  )
  await page.route('**/api/v1/setup/test', (route) => route.fulfill({ status: 204 }))
  let submitted = ''
  await page.route('**/api/v1/setup/complete', async (route) => {
    submitted = route.request().postDataJSON().client_base_url
    if (rejectSave) return route.fulfill({ status: 503, json: { error: 'Setup storage unavailable' } })
    completed = true
    await route.fulfill({ json: { mode: 'server' } })
  })
  await page.goto('/setup')
  const address = page.locator('#setup-client-base-url')
  await expect(address).toHaveValue(new URL(page.url()).origin)
  await address.fill('https://entry.example:8443/my/stravia')
  await page.locator('#setup-username').fill('administrator')
  await page.locator('#setup-password').fill('a-secure-setup-password')
  await page.locator('#setup-confirm-password').fill('a-secure-setup-password')
  await page.getByRole('button', { name: 'Test connection', exact: true }).click()
  await page.locator('form button[type="submit"]').click()
  await expect(address).toHaveValue('https://entry.example:8443/my/stravia')
  await expect(page.locator('form').getByRole('alert')).toBeVisible()
  await expect(page.locator('form button[type="submit"]')).toBeEnabled()
  expect(completed).toBe(false)
  rejectSave = false
  await page.locator('form button[type="submit"]').click()
  await expect(page).toHaveURL(/\/login$/)
  expect(submitted).toBe('https://entry.example:8443/my/stravia')
})

const boxOf = (page: Page, selector: string) =>
  page.evaluate((selector) => {
    const element = document.querySelector(selector)
    if (!element) throw new Error(`Missing element: ${selector}`)
    const { x, y, width, height } = element.getBoundingClientRect()
    return { x, y, width, height, right: x + width, bottom: y + height }
  }, selector)

test('settings fields align in wide containers and stack in narrow containers', async ({ page }) => {
  await page.setViewportSize({ width: 1500, height: 900 })
  await page.goto('/account')
  await expect(page.locator('#theme-preference')).toBeVisible()
  await page.evaluate(() => document.fonts.ready.then(() => undefined))

  const panel = '[data-slot="settings-section-panel"]'
  const panelInset = 16
  const widePanel = await boxOf(page, panel)
  const wideLabel = await boxOf(page, '#appearance [data-slot="setting-row"] span')
  const wideTheme = await boxOf(page, '#theme-preference')
  const wideLanguage = await boxOf(page, '#interface-language')
  expect(wideLabel.right).toBeLessThan(wideTheme.x)
  // Segmented controls hug their content and sit on the panel's inner right edge.
  expect(Math.abs(widePanel.right - panelInset - wideTheme.right)).toBeLessThan(1.5)
  expect(Math.abs(widePanel.right - panelInset - wideLanguage.right)).toBeLessThan(1.5)
  // The row top-aligns its title with the control.
  expect(Math.abs(wideLabel.y - wideTheme.y)).toBeLessThan(12)

  await page.goto('/settings?view=data')
  await expect(page.locator('#log-retention')).toBeVisible()
  await page.evaluate(() => document.fonts.ready.then(() => undefined))
  const dataPanel = await boxOf(page, panel)
  const retention = await boxOf(page, '#log-retention')
  const clientAddress = await boxOf(page, '#artifact-client-base-url')
  expect(Math.abs(retention.width - 112)).toBeLessThan(1)
  expect(Math.abs(dataPanel.right - panelInset - retention.right)).toBeLessThan(1.5)
  // Free-text rows stack: the title sits above a control that fills the panel's inner width.
  const clientAddressLabel = await boxOf(page, 'label[for="artifact-client-base-url"]')
  expect(clientAddressLabel.bottom).toBeLessThanOrEqual(clientAddress.y)
  expect(Math.abs(clientAddress.x - dataPanel.x - panelInset)).toBeLessThan(1.5)
  expect(Math.abs(dataPanel.right - panelInset - clientAddress.right)).toBeLessThan(1.5)

  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', (route) =>
    route.fulfill({
      json: {
        data: settingResponse(route, { proxies: [{ id: 'proxy-1', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }),
      },
    }),
  )
  await page.goto('/settings?view=network')
  await expect(page.locator('#proxy')).toContainText('Tokyo')
  const networkPanel = await boxOf(page, panel)
  const addProxy = await page
    .locator('#proxy')
    .getByRole('button', { name: 'Add proxy', exact: true })
    .boundingBox()
    .then((box) => box!)
  const systemTitle = await page
    .locator('#proxy')
    .getByText('System proxy', { exact: true })
    .boundingBox()
    .then((box) => box!)
  const systemProbe = await page
    .locator('#proxy')
    .getByRole('button', { name: 'Probe IP', exact: true })
    .first()
    .boundingBox()
    .then((box) => box!)
  const savedProbe = await page
    .locator('#proxy')
    .getByRole('button', { name: 'Probe IP', exact: true })
    .nth(1)
    .boundingBox()
    .then((box) => box!)
  const savedMore = await page
    .locator('#proxy')
    .getByRole('button', { name: 'More actions', exact: true })
    .boundingBox()
    .then((box) => box!)
  expect(Math.abs(addProxy.x + addProxy.width - networkPanel.right)).toBeLessThan(1.5)
  expect(Math.abs(systemTitle.x - networkPanel.x - panelInset)).toBeLessThan(1.5)
  expect(Math.abs(networkPanel.right - panelInset - (savedMore.x + savedMore.width))).toBeLessThan(1.5)
  expect(Math.abs(systemProbe.x - savedProbe.x)).toBeLessThan(1.5)

  await page.setViewportSize({ width: 500, height: 900 })
  await page.goto('/account')
  await expect(page.locator('#theme-preference')).toBeVisible()
  const narrowLabel = await boxOf(page, '#appearance [data-slot="setting-row"] span')
  const narrowTheme = await boxOf(page, '#theme-preference')
  const narrowLanguage = await boxOf(page, '#interface-language')
  expect(narrowLabel.bottom).toBeLessThanOrEqual(narrowTheme.y)
  expect(narrowTheme.x).toBeCloseTo(narrowLanguage.x, 0)
  await page.goto('/settings?view=data')
  await expect(page.getByRole('spinbutton', { name: 'Retention period (days)', exact: true })).toBeVisible()
  const narrowDataPanel = await boxOf(page, panel)
  const narrowRetention = await boxOf(page, '#log-retention')
  expect(Math.abs(narrowRetention.width - (narrowDataPanel.width - panelInset * 2))).toBeLessThan(2)
  await page.goto('/settings?view=network')
  await expect(page.locator('#proxy')).toContainText('System proxy')
  const narrowSystemTitle = await page
    .locator('#proxy')
    .getByText('System proxy', { exact: true })
    .boundingBox()
    .then((box) => box!)
  const narrowSystemProbe = await page
    .locator('#proxy')
    .getByRole('button', { name: 'Probe IP', exact: true })
    .first()
    .boundingBox()
    .then((box) => box!)
  expect(narrowSystemTitle.y + narrowSystemTitle.height).toBeLessThanOrEqual(narrowSystemProbe.y)
})

test('settings column stays 48rem and independently centered on ultra-wide screens', async ({ page }) => {
  await page.setViewportSize({ width: 2560, height: 1440 })
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  const rem = 16
  const rows = [
    ['/account', '#appearance [data-slot="setting-row"] span', '#theme-preference', 'inline'],
    ['/settings?view=data', 'label[for="log-retention"]', '#log-retention', 'inline'],
    ['/settings?view=data', 'label[for="artifact-client-base-url"]', '#artifact-client-base-url', 'stacked'],
  ] as const
  const edges: number[] = []
  for (const [url, labelSelector, controlSelector, layout] of rows) {
    await page.goto(url)
    await expect(page.locator(controlSelector)).toBeVisible()
    await page.evaluate(() => document.fonts.ready.then(() => undefined))
    const label = await boxOf(page, labelSelector)
    const control = await boxOf(page, controlSelector)
    const column = await boxOf(page, url === '/account' ? '#appearance' : '.settings-column')
    if (layout === 'inline') expect(control.x - label.right).toBeGreaterThan(0)
    else expect(control.y).toBeGreaterThanOrEqual(label.bottom)
    expect(control.right - label.x).toBeLessThanOrEqual(48 * rem + 1)
    expect(column.width).toBeLessThanOrEqual(48 * rem + 1)
    if (url !== '/account') edges.push(control.right - column.x)
    const route = await boxOf(page, '.route-page')
    expect(Math.abs(column.x - route.x - (route.right - column.right))).toBeLessThan(1)
    if (url === '/account') expect(Math.abs(column.x - (await boxOf(page, '.route-page-header')).x)).toBeLessThan(1)
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth),
    ).toBe(true)
  }
  // Both system settings controls end on the same edge.
  expect(Math.max(...edges) - Math.min(...edges)).toBeLessThan(1)

  await page.goto('/settings?view=network')
  await expect(page.locator('#proxy')).toContainText('System proxy')
  const networkColumn = await boxOf(page, '.settings-column')
  const networkPanel = await boxOf(page, '#proxy [data-slot="settings-section-panel"]')
  const networkRoute = await boxOf(page, '.route-page')
  expect(networkColumn.width).toBeCloseTo(48 * rem, 0)
  expect(Math.abs(networkPanel.right - networkColumn.right)).toBeLessThan(1)
  expect(Math.abs(networkColumn.x - networkRoute.x - (networkRoute.right - networkColumn.right))).toBeLessThan(1)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth)).toBe(
    true,
  )
})

test('horizontal settings links align with the title above an independently centered column', async ({ page }) => {
  for (const width of [320, 390, 1100, 1440, 2560]) {
    await page.setViewportSize({ width, height: 900 })
    await page.goto('/settings')
    await expect(page.locator('#currency')).toBeVisible()
    await page.evaluate(() => document.fonts.ready.then(() => undefined))
    const route = await boxOf(page, '.route-page')
    const title = await boxOf(page, '.route-page-header h1')
    const bar = await boxOf(page, '.route-tab-bar')
    const column = await boxOf(page, '.settings-column')
    const nav = page.getByRole('navigation', { name: 'Settings sections' })
    const links = await nav.getByRole('link').evaluateAll((nodes) =>
      nodes.map((node) => {
        const { x, y, right } = node.getBoundingClientRect()
        return { x, y, right }
      }),
    )
    expect(bar.x).toBeCloseTo(route.x, 0)
    expect(bar.width).toBeCloseTo(route.width, 0)
    expect(bar.y).toBeGreaterThanOrEqual(title.bottom)
    expect(title.x).toBeCloseTo(route.x + Math.max(0, (route.width - 72 * 16) / 2), 0)
    expect(links).toHaveLength(4)
    expect(links[0].x).toBeCloseTo(title.x, 0)
    for (let index = 1; index < links.length; index += 1) {
      expect(links[index].y).toBeCloseTo(links[0].y, 0)
      expect(links[index].x).toBeGreaterThan(links[index - 1].right)
    }
    expect(links[links.length - 1].right).toBeLessThanOrEqual(bar.right + 1)
    expect(column.y).toBeGreaterThan(bar.bottom)
    expect(column.width).toBeCloseTo(Math.min(route.width, 48 * 16), 0)
    expect(Math.abs(column.x - route.x - (route.right - column.right))).toBeLessThan(1)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  }
})

test('settings groups are links with history, current state, and a General fallback', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await page.goto('/admin')
  await page.getByRole('link', { name: 'System settings', exact: true }).click()
  await expect(page).toHaveURL(/\/admin\/settings$/)
  const nav = page.getByRole('navigation', { name: 'Settings sections' })
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('System settings')
  await expect(nav.getByRole('link')).toHaveText(['General', 'Network', 'Data', 'Advanced'])
  await expect(nav.getByRole('link', { name: 'General' })).toHaveAttribute('aria-current', 'page')
  await expect(page).toHaveTitle('General · System settings · Stravia')

  const network = nav.getByRole('link', { name: 'Network' })
  await network.press('Enter')
  await expect(page).toHaveURL(/\/admin\/settings\?view=network$/)
  await expect(network).toBeFocused()
  await expect(page.locator('#desktop-fixed-port, #desktop-launch-at-login, #credentials, #appearance')).toHaveCount(0)
  await expect(network).toHaveAttribute('aria-current', 'page')
  await expect(nav.getByRole('link', { name: 'General' })).not.toHaveAttribute('aria-current', 'page')
  await expect(page).toHaveTitle('Network · System settings · Stravia')
  await expect(page.getByRole('heading', { level: 2 })).toHaveText(['Proxy'])
  await nav.getByRole('link', { name: 'Advanced' }).click()
  await expect(page.getByRole('heading', { level: 2 })).toHaveText([
    'Rate-limit queueing (RPM)',
    'Diagnostics',
    'OpenAPI documentation',
  ])
  await page.goBack()
  await expect(page).toHaveURL(/view=network$/)
  await expect(page.getByRole('heading', { level: 2, name: 'Proxy' })).toBeVisible()

  // Unknown or differently-cased values show General without rewriting the address.
  for (const view of ['billing', 'Network', '']) {
    await page.goto(`/settings?view=${view}`)
    await expect(nav.getByRole('link', { name: 'General' })).toHaveAttribute('aria-current', 'page')
    await expect(page.getByRole('heading', { level: 2, name: 'Custom currency' })).toBeVisible()
    await expect(page).toHaveURL(new RegExp(`/settings\\?view=${view}$`))
  }
})

test.describe('touch settings', () => {
  test.use({ hasTouch: true })
  for (const width of [390, 320]) {
    test(`section links and the final action stay reachable at ${width}px`, async ({ page }) => {
      await page.setViewportSize({ width, height: 480 })
      await page.goto('/admin/settings?view=general#updates')
      const updates = page.getByRole('heading', { name: 'Updates', exact: true })
      await expect(updates).toBeFocused()
      const nav = page.getByRole('navigation', { name: 'Settings sections' })
      await expect(nav).toBeInViewport({ ratio: 1 })
      const advanced = nav.getByRole('link', { name: 'Advanced' })
      expect((await advanced.boundingBox())!.height).toBeGreaterThanOrEqual(44)
      const heading = (await updates.boundingBox())!
      const tabs = (await nav.boundingBox())!
      const main = (await page.getByRole('main').boundingBox())!
      expect(tabs.y).toBeCloseTo(main.y, 0)
      expect(heading.y).toBeGreaterThan(tabs.y + tabs.height)
      await advanced.tap()
      const queue = page.getByRole('heading', { name: 'Rate-limit queueing (RPM)' })
      await expect(queue).toBeInViewport({ ratio: 1 })
      expect((await queue.boundingBox())!.y).toBeGreaterThan(tabs.y + tabs.height)
      const diagnostics = page.getByRole('heading', { name: 'Diagnostics', exact: true })
      await diagnostics.scrollIntoViewIfNeeded()
      await expect(diagnostics).toBeInViewport({ ratio: 1 })
      const download = page.getByRole('button', { name: 'Download performance data' })
      await download.scrollIntoViewIfNeeded()
      await expect(download).toBeInViewport({ ratio: 1 })
      await download.tap({ trial: true })
    })
  }
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`diagnostics storage totals stay visible beside the clear action (${locale})`, async ({ page }) => {
    await page.addInitScript((language) => localStorage.setItem('stravia-locale', language), locale)
    await page.setViewportSize({ width: 320, height: 640 })
    await page.goto('/admin/settings?view=advanced')
    const summary = page.getByText(
      locale === 'zh-CN' ? /^最近 1 小时 .*已保存 .*条错误/ : /^Last hour: .*Saved: .*errors/,
    )
    const clear = page.getByRole('button', { name: locale === 'zh-CN' ? /清除 Debug/ : 'Clear debug data' })
    await expect(summary).toBeVisible()
    await expect(clear).toBeVisible()
    for (const width of [320, 390]) {
      await page.setViewportSize({ width, height: 640 })
      const text = (await summary.boundingBox())!
      const action = (await clear.boundingBox())!
      expect(text.x + text.width).toBeLessThanOrEqual(width)
      expect(text.y + text.height).toBeLessThanOrEqual(action.y + 1)
      expect(action.x + action.width).toBeLessThanOrEqual(width)
      expect(
        await summary.evaluate((el) => el.scrollWidth <= el.clientWidth && el.scrollHeight <= el.clientHeight),
      ).toBe(true)
    }
  })
}

test('large text keeps diagnostics actions readable in the narrowest settings column', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 540 })
  await page.goto('/admin/settings?view=advanced')
  await page.addStyleTag({ content: ':root { font-size: 200% }' })
  const download = page.getByRole('button', { name: 'Download performance data' })
  await download.scrollIntoViewIfNeeded()
  await expect(download).toBeInViewport({ ratio: 1 })
  const main = page.getByRole('main')
  expect(await main.evaluate((node) => node.scrollWidth - node.clientWidth)).toBeLessThanOrEqual(1)
})

test('an old preference read cannot undo local writes or swallow a newer sync request', async ({ page }) => {
  const stale = Promise.withResolvers<void>()
  const readStarted = Promise.withResolvers<void>()
  const writeStarted = Promise.withResolvers<void>()
  const save = Promise.withResolvers<void>()
  let holdRead = false
  let palette = 'sky'
  let background = 'none'
  await page.route('**/api/v1/account/preferences', async (route) => {
    if (route.request().method() === 'PUT') {
      writeStarted.resolve()
      await save.promise
      palette = route.request().postDataJSON().palette
      return route.fulfill({ json: { ok: true } })
    }
    const data = {
      owner: 'playwright-admin',
      palette,
      background,
      custom: null,
      theme: null,
      locale: null,
      number_scale: null,
      experimental: null,
    }
    if (holdRead) {
      holdRead = false
      readStarted.resolve()
      await stale.promise
    }
    await route.fulfill({ json: { data } })
  })
  await page.goto('/account')
  await expect(page.getByRole('radio', { name: 'Glaze' })).toBeChecked()
  holdRead = true
  await page.evaluate(() => window.dispatchEvent(new Event('online')))
  await readStarted.promise
  const iris = page.getByRole('radio', { name: 'Indigo' })
  await iris.click()
  await writeStarted.promise
  background = 'winter'
  await page.evaluate(() => window.dispatchEvent(new Event('online')))
  save.resolve()
  const winter = page.getByRole('radio', { name: 'Winter' })
  await expect(winter).toBeChecked()
  expect(palette).toBe('iris')
  const oldResponse = page.waitForResponse('**/api/v1/account/preferences')
  stale.resolve()
  await (await oldResponse).finished()
  await expect(winter).toBeChecked()
  await expect(iris).toBeChecked()
})

test('hosts without account credentials still offer personal preferences', async ({ page }) => {
  await page.route('**/api/v1/auth/state', (route) =>
    route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
  )
  await page.goto('/account')
  await expect(page.getByRole('heading', { name: 'Appearance' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Account', exact: true })).toHaveCount(0)
})

test('personal limits show the amount without guessing an unavailable currency', async ({ page }) => {
  await page.route('**/api/v1/currency', (route) => route.fulfill({ status: 503, json: { error: 'Unavailable' } }))
  await page.route('**/api/v1/user-quota/spend', (route) =>
    route.fulfill({
      json: {
        data: {
          user_id: 'playwright-admin',
          can_manage: true,
          spend_limit: '38.45',
          spend_available: '16.00',
          spend_reset_policy: null,
          spend: { spent: '22.45', reset_at: null, next_reset_at: null },
        },
      },
    }),
  )
  await page.goto('/admin/settings?view=general')
  const limits = page.locator('#user-limits')
  await expect(limits).toContainText('Custom currency could not be loaded')
  await expect(limits).toContainText('38.45')
  await expect(limits).not.toContainText('$')
  await expect(limits.getByRole('button', { name: 'Remove personal spend limit' })).toBeEnabled()
})

test('web personal settings group preferences and credentials without device controls', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 740 })
  await page.goto('/settings')
  const trigger = page.getByRole('banner').getByRole('button', { name: 'More actions', exact: true })
  await trigger.press('Enter')
  await page.getByRole('menuitem', { name: 'Personal settings' }).press('Enter')
  await expect(page).toHaveURL(/\/account$/)
  await expect(trigger).toBeFocused()
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Personal settings')
  await expect(page.getByRole('heading', { level: 2 })).toHaveText(['Appearance', 'Account', 'Experimental features'])
  await expect(
    page.locator('#desktop-launch-at-login, #desktop-silent-start, #proxy, #desktop-fixed-port'),
  ).toHaveCount(0)
  await expect(page.locator('#device')).toHaveCount(0)
  await expect(page.locator('#experimental-features').getByRole('switch')).toBeEnabled()
  expect(await page.getByRole('main').evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
})

test('server settings omit desktop-only controls', async ({ page }) => {
  await page.goto('/settings')
  const nav = page.getByRole('navigation', { name: 'Settings sections' })
  for (const name of ['General', 'Network']) {
    await nav.getByRole('link', { name }).click()
    await expect(nav.getByRole('link', { name })).toHaveAttribute('aria-current', 'page')
    await expect(page.getByRole('heading', { name: 'Startup', exact: true })).toHaveCount(0)
    await expect(page.getByRole('heading', { name: 'Client', exact: true })).toHaveCount(0)
    await expect(page.locator('#desktop-fixed-port, #desktop-launch-at-login')).toHaveCount(0)
  }
})

test('account username and password are edited independently in separate sheets', async ({ page }) => {
  const submissions: unknown[] = []
  let rejectNextCurrentPassword = true
  await page.route('**/api/v1/auth/credentials', async (route) => {
    const body = route.request().postDataJSON() as { current_password?: string; username?: string; password?: string }
    submissions.push(body)
    if (rejectNextCurrentPassword) {
      rejectNextCurrentPassword = false
      await route.fulfill({ status: 401, json: { error: 'invalid_credentials', code: 'invalid_credentials' } })
      return
    }
    if (body.password !== undefined) {
      await route.fulfill({ status: 204 })
      return
    }
    await route.fulfill({ status: 200, json: { username: body.username, sessions_revoked: false } })
  })
  await page.goto('/account')
  await expect(page.getByRole('main').getByText('playwright-admin', { exact: true })).toBeVisible()

  // Edit username sheet: unchanged username disables save, wrong current password stays on sheet.
  await page.getByRole('button', { name: 'Edit Username' }).click()
  const usernameSheet = page.getByRole('dialog', { name: 'Change username' })
  const saveUsername = usernameSheet.getByRole('button', { name: 'Save username', exact: true })
  await expect(usernameSheet.getByLabel('Username')).toHaveValue('playwright-admin')
  await expect(saveUsername).toBeDisabled()
  await usernameSheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(usernameSheet).toHaveCount(0)
  await expect(page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })).toHaveCount(0)

  await page.getByRole('button', { name: 'Edit Username' }).click()
  await usernameSheet.getByLabel('Username').fill('alice')
  await usernameSheet.getByLabel('Current password').fill('wrong-password')
  await saveUsername.click()
  await expect(usernameSheet.getByRole('alert')).toHaveText('Current password is incorrect.')
  await expect(page).toHaveURL(/\/account$/)

  await usernameSheet.getByLabel('Current password').fill('old-password')
  await saveUsername.click()
  await expect(usernameSheet).toHaveCount(0)
  await expect(page.getByRole('main').getByText('alice', { exact: true })).toBeVisible()
  expect(submissions[1]).toEqual({ current_password: 'old-password', username: 'alice' })

  // Edit password sheet: states every session signs out, validates confirmation, and submits password-only payload.
  await page.getByRole('button', { name: 'Edit Password' }).click()
  const passwordSheet = page.getByRole('dialog', { name: 'Change password' })
  await expect(passwordSheet.getByText('Saving signs out every session.')).toBeVisible()
  const savePassword = passwordSheet.getByRole('button', { name: 'Save password', exact: true })
  await expect(savePassword).toBeDisabled()
  await passwordSheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(passwordSheet).toHaveCount(0)
  await expect(page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })).toHaveCount(0)

  await page.getByRole('button', { name: 'Edit Password' }).click()
  await passwordSheet.getByLabel('Current password').fill('old-password')
  await passwordSheet.getByLabel('New password').fill('new-password')
  await passwordSheet.getByLabel('Confirm password').fill('different')
  await expect(passwordSheet.getByText('The passwords must match.')).toBeVisible()
  await expect(savePassword).toBeDisabled()
  await passwordSheet.getByLabel('Confirm password').fill('new-password')
  await passwordSheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  const discard = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  await expect(discard).toBeVisible()
  await discard.getByRole('button', { name: 'Discard changes', exact: true }).click()
  await expect(passwordSheet).toHaveCount(0)

  await page.getByRole('button', { name: 'Edit Password' }).click()
  await expect(passwordSheet.getByLabel('Current password')).toHaveValue('')
  await passwordSheet.getByLabel('Current password').fill('old-password')
  await passwordSheet.getByLabel('New password').fill('new-password')
  await passwordSheet.getByLabel('Confirm password').fill('new-password')
  await savePassword.click()
  await expect.poll(() => submissions.at(-1)).toEqual({ current_password: 'old-password', password: 'new-password' })
})

test('unconfigured web search requires selecting an External Route before enabling and supports unlinking', async ({
  page,
}) => {
  let searchConfig = {
    revision: 0,
    enabled: false,
    backend: null as { kind: string; route_id: string | null } | null,
    updated_at: '',
  }
  const searchSaves: unknown[] = []
  await page.route('**/api/v1/web-search/config', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON()
      searchSaves.push(input)
      searchConfig = { ...searchConfig, ...input, revision: searchConfig.revision + 1 }
    }
    await route.fulfill({ json: { data: searchConfig } })
  })
  await page.route('**/api/v1/web-search/external-routes', (route) =>
    route.fulfill({
      json: {
        data: [{ id: 'route-external', model_id: 'external-search', display_name: 'External search', available: true }],
      },
    }),
  )

  await page.goto('/web-search')
  const routePicker = page.getByRole('combobox', { name: 'Search route', exact: true })
  await expect(routePicker).toHaveValue('')
  await expect(page.locator('#web-search-sources')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Edit search route', exact: true })).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Unlink search route', exact: true })).toHaveCount(0)
  const enable = page.getByRole('switch', { name: 'Enable web search' })
  await expect(enable).not.toBeChecked()
  await expect(enable).toBeDisabled()
  await expect(page.getByText('Select an available search route before enabling web search.')).toBeVisible()

  // 直接在页面行内选择路由，选中即保存，无需额外进入编辑抽屉。
  await routePicker.click()
  await page.getByRole('option', { name: 'External search' }).click()
  await expect
    .poll(() => searchSaves)
    .toEqual([
      { revision: 0, enabled: false, backend: { kind: 'external', route_id: 'external-search' }, updated_at: '' },
    ])
  await expect(routePicker).toHaveValue('External search')
  await expect(enable).not.toBeChecked()
  await expect(enable).toBeEnabled()

  await page.reload()
  await expect(routePicker).toHaveValue('External search')
  await enable.click()
  await expect(enable).toBeChecked()

  // 解除路由打开确认抽屉，取消不修改配置，确认后解除并关闭总开关。
  const unlinkSheet = page.getByRole('dialog', { name: 'Unlink search route' })
  await page.getByRole('button', { name: 'Unlink search route', exact: true }).click()
  await expect(unlinkSheet.getByText('Unlinking the search route also turns off web search.')).toBeVisible()
  await unlinkSheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(unlinkSheet).toHaveCount(0)
  await expect(enable).toBeChecked()

  await page.getByRole('button', { name: 'Unlink search route', exact: true }).click()
  await unlinkSheet.getByRole('button', { name: 'Unlink route', exact: true }).click()
  await expect(unlinkSheet).toHaveCount(0)
  await expect
    .poll(() => searchSaves.at(-1))
    .toMatchObject({ enabled: false, backend: { kind: 'external', route_id: null } })
  await expect(routePicker).toHaveValue('')
  await expect(enable).not.toBeChecked()
  await expect(enable).toBeDisabled()
})

test('advanced features keep separate media and web search surfaces', async ({ page }) => {
  let searchConfig = {
    revision: 3,
    enabled: true,
    backend: { kind: 'external', route_id: 'external-search' } as { kind: string; route_id: string | null },
    updated_at: '2026-08-17T00:00:00Z',
  }
  const searchSaves: unknown[] = []
  const mediaConfig = {
    image: {
      revision: 1,
      enabled: true,
      model_id: 'model-media',
      thinking_level: 'high',
      state: 'available',
      eligible_models: [
        {
          id: 'model-media',
          model_id: 'multimodal-model',
          display_name: 'Multimodal model',
          supported_thinking_levels: ['off', 'medium', 'high'],
        },
      ],
    },
    audio: {
      ...disabledAudio,
      enabled: false,
      model_id: null,
      thinking_level: null,
      state: 'disabled',
      eligible_models: [
        {
          id: 'model-audio',
          model_id: 'listener-model',
          display_name: 'Listener model',
          supported_thinking_levels: ['medium'],
        },
      ],
    },
  } satisfies MediaUnderstandingConfigView

  await page.route('**/api/v1/web-search/config', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON()
      searchSaves.push(input)
      searchConfig = { ...searchConfig, ...input, revision: searchConfig.revision + 1 }
    }
    await route.fulfill({ json: { data: searchConfig } })
  })
  await page.route('**/api/v1/web-search/external-routes', async (route) => {
    await route.fulfill({
      json: {
        data: [
          { id: 'route-external', model_id: 'external-search', display_name: 'External search', available: true },
          { id: 'route-second', model_id: 'second-search', display_name: 'Second search', available: true },
        ],
      },
    })
  })
  await page.route('**/api/v1/media-understanding', async (route) => {
    await route.fulfill({ json: { data: mediaConfig } })
  })

  await page.setViewportSize({ width: 2560, height: 1440 })
  await page.goto('/media-understanding')
  const navigation = page.getByRole('navigation', { name: 'Primary navigation' })
  const defaults = navigation.getByRole('link', { name: 'Global defaults', exact: true })
  await expect(defaults).toHaveAttribute('aria-current', 'page')
  const title = page.getByRole('heading', { level: 1, name: 'Media understanding', exact: true })
  await expect(title).toBeVisible()
  const enable = page.getByRole('switch', { name: 'Enable image understanding' })
  await expect(enable).toBeChecked()
  const columnBox = (await enable.locator('xpath=ancestor::section[1]').boundingBox())!
  expect(columnBox.width).toBeLessThanOrEqual(48 * 16 + 1)
  // 页头与设置列同宽，一起在内容容器中居中。
  const routeBox = (await page.locator('.route-page').boundingBox())!
  expect(
    Math.abs(columnBox.x - routeBox.x - (routeBox.x + routeBox.width - columnBox.x - columnBox.width)),
  ).toBeLessThan(2)
  expect(Math.abs(columnBox.x - (await title.boundingBox())!.x)).toBeLessThan(2)
  expect(await page.locator('header').filter({ has: title }).getByRole('switch').count()).toBe(0)
  await expect(page.getByRole('button', { name: 'Save settings', exact: true })).toHaveCount(0)
  await expect(page.getByText('Multimodal model · high', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Edit Image understanding model' }).click()
  const mediaSheet = page.locator('[data-slot="sheet-content"]')
  await expect(mediaSheet.locator('#media-model-image')).toHaveValue('Multimodal model')
  await mediaSheet.locator('#media-model-image').click()
  await expect(page.getByText('multimodal-model', { exact: true })).toBeVisible()
  await page.getByRole('option', { name: 'Multimodal model' }).click()
  await expect(mediaSheet.locator('#media-thinking-level-image')).toHaveText('high')
  await mediaSheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(mediaSheet).toHaveCount(0)
  // 音频理解独立于图片：尚未绑定模型时开关不可用。
  const audioEnable = page.getByRole('switch', { name: 'Enable audio understanding' })
  await expect(audioEnable).not.toBeChecked()
  await expect(audioEnable).toBeDisabled()
  await expect(page.locator('#media-understanding-audio').getByRole('status')).toHaveText('Disabled')
  await expect(page.locator('#media-model-audio')).toHaveValue('')

  await defaults.click()
  await page.getByRole('main').locator('a[href="/admin/web-search"]').click()
  await expect(page).toHaveURL(/\/web-search$/)
  await expect(page.getByRole('heading', { level: 1, name: 'Web search', exact: true })).toBeVisible()
  await expect(page.locator('#web-search-sources')).toHaveCount(0)
  await expect(page.getByRole('switch')).toHaveCount(1)
  const routePicker = page.getByRole('combobox', { name: 'Search route', exact: true })
  await expect(routePicker).toHaveValue('External search')

  await routePicker.click()
  await page.getByRole('option', { name: 'Second search' }).click()
  await expect
    .poll(() => searchSaves)
    .toEqual([
      {
        revision: 3,
        enabled: true,
        backend: { kind: 'external', route_id: 'second-search' },
        updated_at: '2026-08-17T00:00:00Z',
      },
    ])
  await expect(routePicker).toHaveValue('Second search')
})

test('media settings can repair an unavailable binding and preserve the draft after a failed save', async ({
  page,
}) => {
  let rejectSave = true
  let config: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: true,
    model_id: 'media-fixture',
    thinking_level: 'high',
    state: 'unavailable',
    eligible_models: [
      {
        id: 'media-fixture',
        model_id: 'vision-fixture',
        display_name: 'Fixture vision',
        supported_thinking_levels: ['medium'],
      },
    ],
  }
  const submitted: unknown[] = []
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON()
      submitted.push(input)
      if (rejectSave) {
        await route.fulfill({ status: 503, json: { error: 'Fixture media save unavailable' } })
        return
      }
      config = { ...config, ...input, state: 'available' }
    }
    await route.fulfill({ json: { data: { image: config, audio: disabledAudio } } })
  })
  await page.goto('/media-understanding')
  const unavailable = page.getByRole('status').filter({ hasText: 'Saved media settings are unavailable' })
  await expect(unavailable).toBeVisible()
  await expect(page.getByText('Fixture vision · high', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Edit Image understanding model' }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await expect(sheet.locator('#media-model-image')).toHaveValue('Fixture vision')
  await expect(sheet.locator('#media-thinking-level-image')).toHaveText('medium')
  const save = sheet.getByRole('button', { name: 'Save image understanding model', exact: true })
  await expect(save).toBeEnabled()
  await save.click()
  await expect(sheet.getByRole('alert').filter({ hasText: 'Request failed' })).toBeVisible()
  await expect(sheet).not.toContainText('Fixture media save unavailable')
  await expect(sheet.locator('#media-model-image')).toHaveValue('Fixture vision')
  await expect(sheet.locator('#media-thinking-level-image')).toHaveText('medium')
  await expect(unavailable).toBeVisible()
  rejectSave = false
  await save.click()
  await expect(sheet).toHaveCount(0)
  await expect(unavailable).toHaveCount(0)
  await expect(page.getByText('Fixture vision · medium', { exact: true })).toBeVisible()
  expect(submitted).toEqual([
    { revision: 1, enabled: true, model_id: 'media-fixture', thinking_level: 'medium' },
    { revision: 1, enabled: true, model_id: 'media-fixture', thinking_level: 'medium' },
  ])
})

test('media activation saves only confirmed configuration without discarding the model draft', async ({ page }) => {
  let config: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: true,
    model_id: 'media-fixture',
    thinking_level: 'high',
    state: 'available',
    eligible_models: [
      {
        id: 'media-fixture',
        model_id: 'vision-fixture',
        display_name: 'Fixture vision',
        supported_thinking_levels: ['medium', 'high'],
      },
    ],
  }
  const submitted: unknown[] = []
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON()
      submitted.push(input)
      config = { ...config, ...input }
    }
    await route.fulfill({ json: { data: { image: config, audio: disabledAudio } } })
  })
  await page.goto('/media-understanding')
  await page.getByRole('button', { name: 'Edit Image understanding model' }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await sheet.locator('#media-thinking-level-image').click()
  await page.getByRole('option', { name: 'medium', exact: true }).click()
  // 有未保存的绑定草稿时，Escape 先确认；保留编辑后草稿仍在。
  const discard = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })
  await page.keyboard.press('Escape')
  await expect(discard).toBeVisible()
  await discard.getByRole('button', { name: 'Keep editing' }).click()
  await expect(discard).toHaveCount(0)
  await expect(sheet.locator('#media-thinking-level-image')).toHaveText('medium')
  await sheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  await discard.getByRole('button', { name: 'Discard changes' }).click()
  await expect(sheet).toHaveCount(0)
  expect(submitted).toEqual([])
  await expect(page.getByText('Fixture vision · high', { exact: true })).toBeVisible()

  await page.getByRole('button', { name: 'Edit Image understanding model' }).click()
  await sheet.locator('#media-thinking-level-image').click()
  await page.getByRole('option', { name: 'medium', exact: true }).click()
  expect(submitted).toEqual([])
  await sheet.getByRole('button', { name: 'Save image understanding model', exact: true }).click()
  await expect(sheet).toHaveCount(0)
  expect(submitted).toEqual([{ revision: 1, enabled: true, model_id: 'media-fixture', thinking_level: 'medium' }])
  await expect(page.getByText('Fixture vision · medium', { exact: true })).toBeVisible()

  // 独立启停只提交服务器确认的配置。
  const toggle = page.getByRole('switch', { name: 'Enable image understanding' })
  await toggle.click()
  await expect(toggle).not.toBeChecked()
  await expect(toggle).toBeEnabled()
  expect(submitted.at(-1)).toEqual({ revision: 1, enabled: false, model_id: 'media-fixture', thinking_level: 'medium' })
  await page.reload()
  await expect(toggle).not.toBeChecked()
  await expect(page.getByText('Fixture vision · medium', { exact: true })).toBeVisible()
})

test('audio understanding saves to its own endpoint without touching the image binding', async ({ page }) => {
  const image: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: true,
    model_id: 'media-fixture',
    thinking_level: 'high',
    state: 'available',
    eligible_models: [
      {
        id: 'media-fixture',
        model_id: 'vision-fixture',
        display_name: 'Fixture vision',
        supported_thinking_levels: ['medium', 'high'],
      },
    ],
  }
  let audio: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    ...disabledAudio,
    eligible_models: [
      {
        id: 'audio-fixture',
        model_id: 'listener-fixture',
        display_name: 'Listener model',
        supported_thinking_levels: ['medium', 'high'],
      },
    ],
  }
  const submitted: { path: string; body: UpdateMediaUnderstandingConfig }[] = []
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      const body = route.request().postDataJSON() as UpdateMediaUnderstandingConfig
      submitted.push({ path: new URL(route.request().url()).pathname, body })
      audio = { ...audio, ...body, state: body.model_id ? 'available' : 'disabled' }
    }
    await route.fulfill({ json: { data: { image, audio } } })
  })
  await page.goto('/media-understanding')
  const audioSection = page.locator('#media-understanding-audio')
  const audioToggle = page.getByRole('switch', { name: 'Enable audio understanding' })
  await expect(audioToggle).toBeDisabled()
  await audioSection.locator('#media-model-audio').click()
  await page.getByRole('option', { name: 'Listener model' }).click()
  await expect(audioSection.locator('#media-thinking-level-audio')).toHaveText('medium')
  await audioSection.getByRole('button', { name: 'Save audio settings', exact: true }).click()
  await expect
    .poll(() => submitted)
    .toEqual([
      {
        path: '/api/v1/media-understanding/audio',
        body: {
          revision: 1,
          enabled: false,
          mode: 'native_inference',
          model_id: 'audio-fixture',
          thinking_level: 'medium',
          stt_route_id: null,
          default_language: null,
          default_prompt: null,
          max_audio_duration_sec: null,
        },
      },
    ])
  await expect(audioSection.locator('#media-model-audio')).toHaveValue('Listener model')
  await expect(audioToggle).toBeEnabled()
  await audioToggle.click()
  await expect(audioToggle).toBeChecked()
  expect(submitted.at(-1)).toEqual({
    path: '/api/v1/media-understanding/audio',
    body: {
      revision: 1,
      enabled: true,
      mode: 'native_inference',
      model_id: 'audio-fixture',
      thinking_level: 'medium',
      stt_route_id: null,
      default_language: null,
      default_prompt: null,
      max_audio_duration_sec: null,
    },
  })
  await expect(page.getByText('Fixture vision · high', { exact: true })).toBeVisible()
  await expect(page.getByRole('switch', { name: 'Enable image understanding' })).toBeChecked()
})

test('audio understanding switches to stt_bridge with advanced STT parameters and handles empty routes', async ({
  page,
}) => {
  const image: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: false,
    model_id: null,
    thinking_level: null,
    state: 'disabled',
    eligible_models: [],
  }
  let audio: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: false,
    model_id: null,
    thinking_level: null,
    state: 'disabled',
    mode: 'native_inference',
    stt_route_id: null,
    default_language: null,
    default_prompt: null,
    max_audio_duration_sec: null,
    eligible_models: [],
    eligible_stt_routes: [{ id: 'stt-whisper', model_id: 'whisper-large-v3', display_name: 'Whisper Large v3' }],
    eligible_text_models: [
      {
        id: 'text-analyzer',
        model_id: 'gpt-5-mini',
        display_name: 'GPT-5 Mini',
        supported_thinking_levels: ['medium', 'high'],
      },
    ],
  }
  const submitted: UpdateMediaUnderstandingConfig[] = []
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      const body = route.request().postDataJSON() as UpdateMediaUnderstandingConfig
      submitted.push(body)
      audio = {
        ...audio,
        ...body,
        state: body.enabled && body.stt_route_id && body.model_id ? 'available' : 'disabled',
      }
    }
    await route.fulfill({ json: { data: { image, audio } } })
  })

  await page.goto('/media-understanding')
  const audioSection = page.locator('#media-understanding-audio')
  await audioSection.getByRole('radio', { name: 'Speech-to-text bridge' }).click()
  expect(submitted).toEqual([])

  await audioSection.locator('#media-stt-route-audio').click()
  await expect(page.getByText('whisper-large-v3', { exact: true })).toBeVisible()
  await page.getByRole('option', { name: /Whisper Large v3/ }).click()

  await audioSection.locator('#media-analysis-model-audio').click()
  await expect(page.getByText('gpt-5-mini', { exact: true })).toBeVisible()
  await page.getByRole('option', { name: /GPT-5 Mini/ }).click()
  await expect(audioSection.locator('#media-thinking-level-audio')).toHaveText('medium')

  const advancedToggle = audioSection.getByRole('button', { name: /Advanced STT parameters/ })
  await expect(advancedToggle).toHaveAttribute('aria-expanded', 'false')
  await advancedToggle.click()
  await expect(advancedToggle).toHaveAttribute('aria-expanded', 'true')
  await audioSection.locator('#media-audio-default-language').fill('zh')
  await audioSection.locator('#media-audio-max-duration').fill('300')
  await audioSection.locator('#media-audio-default-prompt').fill('Stravia gateway terms')

  await audioSection.getByRole('button', { name: 'Save audio settings', exact: true }).click()
  await expect
    .poll(() => submitted)
    .toEqual([
      {
        revision: 1,
        enabled: false,
        mode: 'stt_bridge',
        model_id: 'text-analyzer',
        thinking_level: 'medium',
        stt_route_id: 'stt-whisper',
        default_language: 'zh',
        default_prompt: 'Stravia gateway terms',
        max_audio_duration_sec: 300,
      },
    ])
  await expect(audioSection.getByRole('button', { name: 'Save audio settings', exact: true })).toHaveCount(0)

  // Enabling saved stt_bridge config updates status badge to Available.
  const audioToggle = audioSection.getByRole('switch', { name: 'Enable audio understanding' })
  await expect(audioToggle).toBeEnabled()
  await audioToggle.click()
  await expect(audioToggle).toBeChecked()
  await expect(audioSection.getByRole('status').first()).toHaveText('Available')
})

test('audio understanding stt_bridge shows empty-route guidance and preserves draft on backend error', async ({
  page,
}) => {
  const image: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: false,
    model_id: null,
    thinking_level: null,
    state: 'disabled',
    eligible_models: [],
  }
  let audio: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: true,
    model_id: 'removed-text',
    thinking_level: 'medium',
    state: 'unavailable',
    mode: 'stt_bridge',
    stt_route_id: 'removed-stt',
    default_language: 'en',
    default_prompt: null,
    max_audio_duration_sec: null,
    eligible_models: [],
    eligible_stt_routes: [],
    eligible_text_models: [],
  }
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      const body = route.request().postDataJSON() as UpdateMediaUnderstandingConfig
      if (body.enabled) {
        await route.fulfill({
          status: 400,
          json: {
            code: 'MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE',
            error: 'The selected STT Route is unavailable or does not have purpose audio_transcription',
          },
        })
        return
      }
      audio = { ...audio, ...body, state: 'disabled' }
    }
    await route.fulfill({ json: { data: { image, audio } } })
  })

  await page.goto('/media-understanding')
  const audioSection = page.locator('#media-understanding-audio')
  await expect(audioSection.getByRole('status').first()).toHaveText('Unavailable')
  // Both empty-route links point directly to /models/new.
  const addLinks = audioSection.getByRole('link', { name: 'Add a Model' })
  await expect(addLinks).toHaveCount(2)
  await expect(addLinks.nth(0)).toHaveAttribute('href', '/admin/models/new')
  await expect(addLinks.nth(1)).toHaveAttribute('href', '/admin/models/new')

  // Disabling works immediately even while currently invalid.
  const audioToggle = audioSection.getByRole('switch', { name: 'Enable audio understanding' })
  await expect(audioToggle).toBeEnabled()
  await audioToggle.click()
  await expect(audioToggle).not.toBeChecked()
  await expect(audioSection.getByRole('status').first()).toHaveText('Disabled')
})

test('an ineligible saved understanding binding stays visible and clearable at 390 and 320', async ({ page }) => {
  const eligible = [
    {
      id: 'media-fixture',
      model_id: 'vision-fixture',
      display_name: 'Fixture vision',
      supported_thinking_levels: ['medium'] as const,
    },
  ]
  let config: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: false,
    model_id: 'removed-model',
    thinking_level: 'high',
    state: 'unavailable',
    eligible_models: [...eligible],
  }
  const submitted: unknown[] = []
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON() as UpdateMediaUnderstandingConfig
      submitted.push(input)
      config = { ...config, ...input, state: input.model_id ? 'available' : 'unavailable' }
    }
    await route.fulfill({ json: { data: { image: config, audio: disabledAudio } } })
  })
  for (const width of [390, 320]) {
    config = {
      revision: 1,
      enabled: false,
      model_id: 'removed-model',
      thinking_level: 'high',
      state: 'unavailable',
      eligible_models: [...eligible],
    }
    await page.setViewportSize({ width, height: 844 })
    await page.goto('/media-understanding')
    // 已保存但不再合格的绑定仍显示原始技术 ID，而不是「未配置」。
    await expect(page.getByText('removed-model · high', { exact: true })).toBeVisible()
    await expect(page.getByRole('status').filter({ hasText: 'Saved media settings are unavailable' })).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)

    await page.getByRole('button', { name: 'Edit Image understanding model' }).click()
    const sheet = page.locator('[data-slot="sheet-content"]')
    await expect(sheet.locator('#media-model-image')).toHaveValue('')
    const save = sheet.getByRole('button', { name: 'Save image understanding model', exact: true })
    // 功能关闭时允许保存空选择，清除失效绑定。
    await expect(save).toBeEnabled()
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
    await save.click()
    await expect(sheet).toHaveCount(0)
    expect(submitted.at(-1)).toEqual({ revision: 1, enabled: false, model_id: null, thinking_level: null })
    await expect(page.getByText('Not configured', { exact: true })).toBeVisible()
  }
  expect(submitted).toHaveLength(2)
})

test('media understanding verification allows closing and retains the other draft on failed read', async ({ page }) => {
  const gate = Promise.withResolvers<void>()
  let verifying = false
  const model = {
    id: 'fixture',
    model_id: 'fixture',
    display_name: 'Selected model',
    supported_thinking_levels: ['medium', 'high'],
  }
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      verifying = true
      return route.fulfill({ status: 409, json: { code: 'CONFIG_CONFLICT', commit_state: 'none' } })
    }
    if (verifying) {
      await gate.promise
      return route.fulfill({ status: 503, json: { code: 'STORAGE_ERROR' } })
    }
    return route.fulfill({
      json: {
        data: {
          image: {
            revision: 1,
            model_id: 'fixture',
            enabled: true,
            thinking_level: 'high',
            state: 'available',
            eligible_models: [model],
          },
          audio: { ...disabledAudio, eligible_models: [model] },
        },
      },
    })
  })
  await page.goto('/media-understanding')
  const audio = page.locator('#media-model-audio')
  await audio.click()
  await page.getByRole('option', { name: /Selected model/ }).click()
  await page.getByRole('button', { name: 'Edit Image understanding model' }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await sheet.locator('#media-thinking-level-image').click()
  await page.getByRole('option', { name: 'medium', exact: true }).click()
  const save = sheet.getByRole('button', { name: /Save image understanding model/ })
  await save.click()
  await expect(sheet.getByRole('alert')).toBeVisible()
  await expect(save).toBeDisabled()
  await expect(sheet.getByRole('button', { name: 'Close', exact: true })).toBeEnabled()
  gate.resolve()
  await expect(page.getByRole('button', { name: /Retry/ })).toBeAttached()
  await expect(audio).toHaveValue('Selected model')
})

test('media understanding Sheet locks submit, cancel and close while saving', async ({ page }) => {
  let release!: () => void
  const gate = new Promise<void>((resolve) => {
    release = resolve
  })
  let config: MediaUnderstandingKindConfig & { revision: number } = {
    revision: 1,
    enabled: true,
    model_id: 'media-fixture',
    thinking_level: 'high',
    state: 'available',
    eligible_models: [
      {
        id: 'media-fixture',
        model_id: 'vision-fixture',
        display_name: 'Fixture vision',
        supported_thinking_levels: ['medium', 'high'],
      },
    ],
  }
  await page.route('**/api/v1/media-understanding**', async (route) => {
    if (route.request().method() === 'PUT') {
      await gate
      config = { ...config, ...(route.request().postDataJSON() as UpdateMediaUnderstandingConfig) }
    }
    await route.fulfill({ json: { data: { image: config, audio: disabledAudio } } })
  })
  await page.goto('/media-understanding')
  await page.getByRole('button', { name: 'Edit Image understanding model' }).click()
  const sheet = page.locator('[data-slot="sheet-content"]')
  await sheet.locator('#media-thinking-level-image').click()
  await page.getByRole('option', { name: 'medium', exact: true }).click()
  const save = sheet.getByRole('button', { name: /Save image understanding model/ })
  await save.click()
  await expect(save).toBeDisabled()
  await expect(save).toHaveAttribute('aria-busy', 'true')
  await expect(sheet.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
  await expect(sheet.getByRole('button', { name: 'Close', exact: true })).toBeDisabled()
  await page.keyboard.press('Escape')
  await expect(sheet).toBeVisible()
  release()
  await expect(sheet).toHaveCount(0)
  await expect(page.getByText('Fixture vision · medium', { exact: true })).toBeVisible()
})

test('unloaded settings stay non-editable until a failed baseline is recovered', async ({ page }) => {
  let unavailable = true
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', async (route) => {
    await route.fulfill(
      unavailable
        ? { status: 503, json: { error: 'Fixture settings unavailable' } }
        : {
            json: {
              data: settingResponse(route, {
                proxies: [{ id: 'proxy-1', name: 'Tokyo', url: 'http://127.0.0.1:7890' }],
              }),
            },
          },
    )
  })
  await page.goto('/settings?view=network')
  const proxySection = page.locator('#proxy')
  await expect(proxySection.getByRole('alert')).toBeVisible()
  await expect(proxySection.getByRole('button', { name: 'Add proxy', exact: true })).toBeDisabled()
  await expect(proxySection.getByRole('button', { name: 'More actions', exact: true })).toHaveCount(0)
  unavailable = false
  await proxySection.getByRole('alert').getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(proxySection).toContainText('Tokyo')
  await expect(proxySection).toContainText('http://127.0.0.1:7890')
  await expect(proxySection.getByRole('button', { name: 'Add proxy', exact: true })).toBeEnabled()
  await proxySection.getByRole('button', { name: 'More actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Edit', exact: true }).click()
  await expect(page.locator('#proxy-name')).toHaveValue('Tokyo')
  await expect(page.locator('#proxy-url')).toHaveValue('http://127.0.0.1:7890')
})

test('proxy URL verification does not hold the editor or retry a rejected read', async ({ page }) => {
  const gate = Promise.withResolvers<void>()
  const started = Promise.withResolvers<void>()
  let writes = 0,
    systemReads = 0
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) => {
    systemReads++
    // A 401 triggers session renewal and replay; reject only the system proxy read.
    return route.fulfill({ status: 403, json: { code: 'forbidden', commit_state: 'none' } })
  })
  await page.route('**/api/v1/settings/outbound_proxy', async (route) => {
    if (route.request().method() === 'PUT') {
      writes++
      return route.fulfill({ status: 409, json: { code: 'CONFIG_CONFLICT', commit_state: 'none' } })
    }
    if (writes) {
      started.resolve()
      await gate.promise
    }
    return route.fulfill({
      json: { data: settingResponse(route, { proxies: [{ id: 'p', name: 'Tokyo', url: 'http://localhost:7890' }] }) },
    })
  })
  try {
    await page.goto('/settings?view=network')
    await page.locator('#proxy').getByRole('button', { name: 'More actions', exact: true }).click()
    await page.getByRole('menuitem', { name: 'Edit', exact: true }).click()
    const sheet = page.getByRole('dialog', { name: 'Edit proxy' })
    await sheet.locator('#proxy-name').fill('Osaka')
    await sheet.getByRole('button', { name: 'Save proxy', exact: true }).click()
    await started.promise
    await expect(sheet.getByRole('alert')).toBeVisible()
    await sheet.getByRole('button', { name: 'Close', exact: true }).click()
    await discardDialog(page).getByRole('button', { name: 'Discard changes' }).click()
    await expect(sheet).toHaveCount(0)
    expect(writes).toBe(1)
    expect(systemReads).toBe(1)
  } finally {
    gate.resolve()
  }
})

test('proxy URL saves one complete snapshot from its sheet and retains the draft after failure', async ({ page }) => {
  let saved = { proxies: [{ id: 'proxy-1', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }
  const submitted: (typeof saved)[] = []
  let rejectSave = true
  let releaseSave: (() => void) | undefined
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', async (route) => {
    if (route.request().method() === 'PUT') {
      const value = route.request().postDataJSON().setting.value as typeof saved
      submitted.push(value)
      const deferred = Promise.withResolvers<void>()
      releaseSave = deferred.resolve
      await deferred.promise
      if (rejectSave) return route.fulfill({ status: 503, json: { error: 'Proxy storage unavailable' } })
      saved = value
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.goto('/settings?view=network')
  const proxySection = page.locator('#proxy')
  const sheet = page.getByRole('dialog', { name: 'Edit proxy' })
  const name = page.locator('#proxy-name')
  const url = page.locator('#proxy-url')
  await proxySection.getByRole('button', { name: 'More actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Edit', exact: true }).click()
  await name.fill('Osaka')
  await url.fill('socks5h://127.0.0.1:1080')
  expect(submitted).toHaveLength(0)
  await sheet.getByRole('button', { name: 'Save proxy', exact: true }).click()
  await expect(name).toBeDisabled()
  await expect(url).toBeDisabled()
  await expect.poll(() => submitted.length).toBe(1)
  expect(submitted).toEqual([{ proxies: [{ id: 'proxy-1', name: 'Osaka', url: 'socks5h://127.0.0.1:1080' }] }])
  releaseSave?.()
  await expect(sheet.getByRole('alert')).toContainText('Request failed')
  await expect(name).toHaveValue('Osaka')
  await expect(url).toHaveValue('socks5h://127.0.0.1:1080')
  expect(saved.proxies[0].url).toBe('http://127.0.0.1:7890')
  rejectSave = false
  await sheet.getByRole('button', { name: 'Save proxy', exact: true }).click()
  await expect.poll(() => submitted.length).toBe(2)
  releaseSave?.()
  await expect(sheet).toHaveCount(0)
  await page.reload()
  await expect(proxySection).toContainText('Osaka')
  await expect(proxySection).toContainText('socks5h://127.0.0.1:1080')
  expect(submitted).toHaveLength(2)
})

test('named proxy list adds and deletes entries while keeping a failed add draft', async ({ page }) => {
  let saved: { proxies: Array<{ id: string; name: string; url: string }> } = { proxies: [] }
  const submitted: (typeof saved)[] = []
  let rejectSave = true
  const deletion = Promise.withResolvers<void>()
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.route('**/api/v1/settings/outbound-proxy/probe', (route) =>
    route.fulfill({
      json: { data: { groups: [], failed_services: [], total_services: 0, probed_at: '2026-11-26T00:00:00Z' } },
    }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', async (route) => {
    if (route.request().method() === 'PUT') {
      const value = route.request().postDataJSON().setting.value as typeof saved
      submitted.push(value)
      if (value.proxies.length === 0) await deletion.promise
      if (rejectSave) return route.fulfill({ status: 503, json: { error: 'Proxy storage unavailable' } })
      saved = value
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.goto('/settings?view=network')
  const proxySection = page.locator('#proxy')
  await expect(proxySection).toContainText('No custom proxies configured.')
  await proxySection.getByRole('button', { name: 'Add proxy', exact: true }).click()
  const sheet = page.getByRole('dialog', { name: 'Add proxy' })
  const name = sheet.locator('#proxy-name')
  const url = sheet.locator('#proxy-url')
  const submit = sheet.getByRole('button', { name: 'Add proxy', exact: true })
  await expect(submit).toBeDisabled()
  await name.fill('Tokyo')
  await url.fill('http://127.0.0.1:7890')
  await expect(submit).toBeEnabled()
  expect(submitted).toHaveLength(0)

  await submit.click()
  await expect(sheet.getByRole('alert')).toContainText('Request failed')
  await expect(name).toHaveValue('Tokyo')
  await expect(url).toHaveValue('http://127.0.0.1:7890')
  expect(submitted).toHaveLength(1)
  expect(saved.proxies).toHaveLength(0)

  rejectSave = false
  await submit.click()
  await expect(sheet).toHaveCount(0)
  await expect(proxySection).toContainText('Tokyo')
  await expect(proxySection).toContainText('http://127.0.0.1:7890')
  expect(submitted).toHaveLength(2)
  expect(saved.proxies).toMatchObject([{ name: 'Tokyo', url: 'http://127.0.0.1:7890' }])
  expect(saved.proxies[0].id).toBeTruthy()
  await page.reload()
  await expect(proxySection).toContainText('Tokyo')

  await proxySection.getByRole('button', { name: 'More actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Delete', exact: true }).click()
  const confirmDelete = page.getByRole('alertdialog', { name: 'Delete proxy' })
  const remove = confirmDelete.getByRole('button', { name: 'Delete', exact: true })
  rejectSave = true
  await remove.click()
  await expect(remove).toBeDisabled()
  await expect(confirmDelete.getByRole('button', { name: 'Cancel' })).toBeDisabled()
  await page.keyboard.press('Escape')
  await expect(confirmDelete).toBeVisible()
  deletion.resolve()
  await expect(confirmDelete.getByRole('alert')).toContainText('Request failed')
  await expect(confirmDelete).toContainText('Tokyo')
  expect(submitted).toHaveLength(3)
  rejectSave = false
  await remove.click()
  await expect(confirmDelete).toHaveCount(0)
  await expect(proxySection).toContainText('No custom proxies configured.')
  await expect(proxySection.getByRole('button', { name: 'Add proxy', exact: true })).toBeFocused()
  expect(saved.proxies).toEqual([])
})

test('update proxy preference uses saved configuration without submitting the proxy draft', async ({ page }) => {
  const savedProxy = { proxies: [{ id: 'proxy-tokyo', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }
  let preference = 'system'
  let configWrites = 0
  const preferences: string[] = []
  let rejectPreference = true
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: 'http://127.0.0.1:8888' } } }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', async (route) => {
    if (route.request().method() === 'PUT') configWrites++
    await route.fulfill({ json: { data: settingResponse(route, savedProxy) } })
  })
  await page.route('**/api/v1/settings/update_proxy_mode', async (route) => {
    if (route.request().method() === 'PUT') {
      const value = String(route.request().postDataJSON().setting.value)
      preferences.push(value)
      if (rejectPreference) return route.fulfill({ status: 503, json: { error: 'Preference unavailable' } })
      preference = value
    }
    await route.fulfill({ json: { data: settingResponse(route, preference) } })
  })
  await page.goto('/settings')
  const selector = page.locator('#update-proxy-mode')
  await expect(selector).toContainText('Use system proxy')
  await selector.click()
  await page.getByRole('option', { name: /Tokyo/ }).click()
  await expect(page.locator('#updates').getByRole('alert')).toBeVisible()
  await expect(selector).toContainText('Use system proxy')
  rejectPreference = false
  await page.locator('#updates').getByRole('alert').getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(selector).toContainText('Tokyo')
  await selector.click()
  await page.getByRole('option', { name: /No proxy/ }).click()
  await expect(selector).toContainText('No proxy')
  expect(preferences).toEqual(['proxy-tokyo', 'proxy-tokyo', 'none'])
  expect(configWrites).toBe(0)
})

test('update proxy preference recovers loading failures without displaying an unchecked default', async ({ page }) => {
  let unavailable = true
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', (route) =>
    route.fulfill({
      json: {
        data: settingResponse(route, { proxies: [{ id: 'proxy-tokyo', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }),
      },
    }),
  )
  await page.route('**/api/v1/settings/update_proxy_mode', (route) =>
    route.fulfill(
      unavailable
        ? { status: 503, json: { error: 'Preference unavailable' } }
        : { json: { data: settingResponse(route, 'proxy-tokyo') } },
    ),
  )
  await page.goto('/settings')
  await expect(page.locator('#updates').getByRole('alert')).toBeVisible()
  await expect(page.locator('#update-proxy-mode')).toHaveCount(0)
  unavailable = false
  await page.locator('#updates').getByRole('alert').getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(page.locator('#update-proxy-mode')).toContainText('Tokyo')
})

test('External Route search activation does not request or depend on web-access sources', async ({ page }) => {
  let config = {
    revision: 1,
    enabled: false,
    backend: { kind: 'external', route_id: 'external-search' },
    updated_at: '2026-09-01T00:00:00Z',
  }
  const unexpectedSourceCalls: string[] = []
  await page.route('**/api/v1/web-search/config', async (route) => {
    if (route.request().method() === 'PUT') {
      config = { ...config, ...route.request().postDataJSON(), revision: config.revision + 1 }
    }
    await route.fulfill({ json: { data: config } })
  })
  await page.route('**/api/v1/web-search/external-routes', (route) =>
    route.fulfill({
      json: {
        data: [{ id: 'route-external', model_id: 'external-search', display_name: 'External search', available: true }],
      },
    }),
  )
  await page.route('**/api/v1/web-access/settings', (route) => {
    if (route.request().method() !== 'GET') unexpectedSourceCalls.push(route.request().url())
    return route.fulfill({ status: 503, json: { error: 'Fetch settings unavailable' } })
  })
  await page.route('**/api/v1/web-provider**', (route) => {
    unexpectedSourceCalls.push(route.request().url())
    return route.fulfill({ status: 503, json: { error: 'Unexpected provider request' } })
  })
  await page.goto('/web-search')
  const searchSwitch = page.getByRole('switch')
  await expect(searchSwitch).toHaveCount(1)
  await expect(searchSwitch).toBeEnabled()
  await searchSwitch.click()
  await expect(searchSwitch).toBeChecked()
  await page.reload()
  await expect(searchSwitch).toBeChecked()
  expect(unexpectedSourceCalls).toEqual([])
})

test('search route selection recovers from revision conflicts after refreshing server state', async ({ page }) => {
  let server = {
    revision: 3,
    enabled: false,
    backend: { kind: 'external', route_id: 'external-search' },
    updated_at: '2026-09-01T00:00:00Z',
  }
  const accepted: Array<Record<string, unknown>> = []
  await page.route('**/api/v1/web-search/config', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON()
      if (input.revision !== server.revision) {
        await route.fulfill({ status: 409, json: { error: 'Fixture revision conflict' } })
        return
      }
      accepted.push(input)
      server = { ...server, ...input, revision: server.revision + 1 }
    }
    await route.fulfill({ json: { data: server } })
  })
  await page.route('**/api/v1/web-search/external-routes', (route) =>
    route.fulfill({
      json: {
        data: [
          { id: 'route-external', model_id: 'external-search', display_name: 'External search', available: true },
          { id: 'route-second', model_id: 'second-search', display_name: 'Second search', available: true },
        ],
      },
    }),
  )
  await page.goto('/web-search')
  const routePicker = page.getByRole('combobox', { name: 'Search route', exact: true })
  await expect(routePicker).toHaveValue('External search')

  // 服务端 revision 推进后，首次即时切换失败回退到确认值并刷新 revision，再次选择即可成功。
  server = { ...server, revision: 4 }
  await routePicker.click()
  await page.getByRole('option', { name: 'Second search' }).click()
  await expect(page.getByRole('alert')).toContainText('Request failed')
  await expect(routePicker).toHaveValue('External search')
  expect(accepted).toHaveLength(0)

  await routePicker.click()
  await page.getByRole('option', { name: 'Second search' }).click()
  await expect
    .poll(() => accepted)
    .toEqual([
      {
        revision: 4,
        enabled: false,
        backend: { kind: 'external', route_id: 'second-search' },
        updated_at: '2026-09-01T00:00:00Z',
      },
    ])
  await expect(routePicker).toHaveValue('Second search')
  await expect(page.getByRole('alert')).toHaveCount(0)
})

test('search route immediate save and unlink confirmation lock controls while saving and recover on failure', async ({
  page,
}) => {
  let saveStatus = 503
  let releaseSave: (() => void) | undefined
  let config = {
    revision: 1,
    enabled: false,
    backend: { kind: 'external', route_id: 'external-search' as string | null },
    updated_at: '2026-09-01T00:00:00Z',
  }
  const saves: unknown[] = []
  await page.route('**/api/v1/web-search/config', async (route) => {
    if (route.request().method() === 'PUT') {
      const input = route.request().postDataJSON()
      saves.push(input)
      const deferred = Promise.withResolvers<void>()
      releaseSave = deferred.resolve
      await deferred.promise
      if (saveStatus !== 200) {
        await route.fulfill({ status: saveStatus, json: { error: 'Fixture search save unavailable' } })
        return
      }
      config = { ...config, ...input, revision: config.revision + 1 }
    }
    await route.fulfill({ json: { data: config } })
  })
  await page.route('**/api/v1/web-search/external-routes', (route) =>
    route.fulfill({
      json: {
        data: [
          { id: 'route-external', model_id: 'external-search', display_name: 'External search', available: true },
          { id: 'route-second', model_id: 'second-search', display_name: 'Second search', available: true },
        ],
      },
    }),
  )
  await page.goto('/web-search')
  const routePicker = page.getByRole('combobox', { name: 'Search route', exact: true })
  const unlinkButton = page.getByRole('button', { name: 'Unlink search route', exact: true })
  const enableSwitch = page.getByRole('switch', { name: 'Enable web search' })

  // 即时保存进行中锁定控件并展示待确认值；失败后回到服务器确认值并显示错误。
  await routePicker.click()
  await page.getByRole('option', { name: 'Second search' }).click()
  await expect.poll(() => saves.length).toBe(1)
  await expect(routePicker).toBeDisabled()
  await expect(unlinkButton).toBeDisabled()
  await expect(enableSwitch).toBeDisabled()
  releaseSave?.()
  await expect(page.getByRole('alert')).toContainText('Request failed')
  await expect(routePicker).toHaveValue('External search')

  // 解除确认抽屉保存中锁定关闭与取消；失败保留抽屉并可重试。
  const unlinkSheet = page.getByRole('dialog', { name: 'Unlink search route' })
  await unlinkButton.click()
  const confirmUnlink = unlinkSheet.getByRole('button', { name: 'Unlink route', exact: true })
  await confirmUnlink.click()
  await expect.poll(() => saves.length).toBe(2)
  await expect(unlinkSheet.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
  await page.keyboard.press('Escape')
  await expect(unlinkSheet).toBeVisible()
  releaseSave?.()
  await expect(unlinkSheet.getByRole('alert')).toContainText('Request failed')

  saveStatus = 200
  await confirmUnlink.click()
  await expect.poll(() => saves.length).toBe(3)
  releaseSave?.()
  await expect(unlinkSheet).toHaveCount(0)
  await expect(routePicker).toHaveValue('')
})

test('web search keeps one settings column with aligned actions and handles unavailable routes at every width', async ({
  page,
}) => {
  await page.route('**/api/v1/web-search/config', (route) =>
    route.fulfill({
      json: {
        data: {
          revision: 2,
          enabled: false,
          backend: { kind: 'external', route_id: 'retired-search-route' },
          updated_at: '2026-09-01T00:00:00Z',
        },
      },
    }),
  )
  await page.route('**/api/v1/web-search/external-routes', (route) =>
    route.fulfill({
      json: {
        data: [
          { id: 'route-external', model_id: 'external-search', display_name: 'External search', available: true },
          {
            id: 'retired-search-route',
            model_id: 'retired-search-route',
            display_name: 'retired-search-route',
            available: false,
          },
        ],
      },
    }),
  )
  await page.setViewportSize({ width: 2560, height: 1440 })
  await page.goto('/web-search')
  const remSize = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize))
  // 扁平设置行铺满设置列：列宽不超过 48rem，页头左缘、开关右缘与解除按钮右缘齐平于同一设置列。
  const column = (await page.locator('[data-slot=setting-row]').first().boundingBox())!
  expect(column.width).toBeLessThanOrEqual(48 * remSize + 1)
  const header = (await page.getByRole('heading', { level: 1, name: 'Web search' }).boundingBox())!
  expect(Math.abs(column.x - header.x)).toBeLessThanOrEqual(1)
  const route = (await page.locator('.route-page').boundingBox())!
  expect(Math.abs(column.x - route.x - (route.x + route.width - column.x - column.width))).toBeLessThanOrEqual(1)
  const unlink = (await page.getByRole('button', { name: 'Unlink search route', exact: true }).boundingBox())!
  expect(Math.abs(unlink.x + unlink.width - (column.x + column.width))).toBeLessThanOrEqual(1.5)
  await expect(page.getByRole('combobox', { name: 'Search route', exact: true })).toHaveValue('retired-search-route')
  const status = page.getByRole('main').locator('[data-slot="alert"][role="status"]')
  await expect(status).toContainText('Unavailable')
  await expect(status.getByRole('link', { name: 'Manage models', exact: true })).toHaveAttribute(
    'href',
    '/admin/models',
  )
  await expect(page.getByRole('switch')).toBeDisabled()

  for (const width of [390, 320]) {
    await page.setViewportSize({ width, height: 844 })
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
  }
})

test('server update notification skips one version without hiding Settings or exposing download', async ({ page }) => {
  const releaseUrl = 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v1.2.0'
  let version = '1.2.0'
  let skippedVersion: string | null = null
  await page.addInitScript(() => {
    window.open = (url) => {
      sessionStorage.setItem('opened-release-url', String(url))
      return null
    }
  })
  let revision = 0
  await page.route('**/api/v1/updates**', async (route) => {
    const pathname = new URL(route.request().url()).pathname
    if (pathname.endsWith('/updates/notes')) {
      await route.fulfill({
        json: {
          data: {
            current_version: '1.0.0',
            target_version: version,
            channel: 'release',
            entries: [
              {
                version,
                tag_name: `v${version}`,
                prerelease: false,
                published_at: '2026-09-04T00:00:00Z',
                release_url: releaseUrl,
                format: 'bilingual-v1',
                default_locale: 'en',
                locales: {
                  'zh-CN': '## 更新亮点\n\n- 应用内可直接阅读双语更新说明。',
                  en: '## Highlights\n\n- Read bilingual release notes directly in Stravia.',
                },
              },
            ],
          },
        },
      })
      return
    }
    if (route.request().method() === 'PUT') {
      revision++
      skippedVersion = route.request().postDataJSON()?.version ?? null
    }
    await route.fulfill({
      json: {
        data: {
          current_version: '1.0.0',
          channel: 'release',
          revision,
          check_status: 'available',
          last_success_at: '2026-09-05T00:00:00Z',
          last_failure: null,
          available_update: {
            version,
            published_at: '2026-09-04T00:00:00Z',
            release_url: releaseUrl,
            manifest_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/download/v1.2.0/stravia-updater.json',
            download_available: true,
            download_error: null,
          },
          skipped: skippedVersion === version,
          download_supported: false,
        },
      },
    })
  })

  await page.clock.install()
  await page.goto('/settings')
  const notificationTitle = page.getByText('A Stravia update is available', { exact: true })
  const topCenterToaster = page.locator('[data-sonner-toaster][data-y-position="top"][data-x-position="center"]')
  const bottomRightToaster = page.locator('[data-sonner-toaster][data-y-position="bottom"][data-x-position="right"]')
  await expect(notificationTitle).toHaveCount(1)
  await expect(bottomRightToaster).toContainText('A Stravia update is available')
  await page.clock.fastForward(60_000)
  await expect(notificationTitle).toHaveCount(1)
  await page.getByRole('button', { name: 'Check for updates', exact: true }).click()
  await expect(page.getByRole('button', { name: 'Check for updates', exact: true })).toBeEnabled()
  await page.getByRole('button', { name: 'Check for updates', exact: true }).click()
  await expect(page.getByRole('button', { name: 'Check for updates', exact: true })).toBeEnabled()
  await expect(notificationTitle).toHaveCount(1)
  await expect(topCenterToaster.locator('[data-sonner-toast]')).toHaveCount(0)
  const notification = page.getByRole('status').filter({ hasText: 'A Stravia update is available' })
  await notification.getByRole('button', { name: 'Close', exact: true }).click()
  await expect(notificationTitle).toHaveCount(0)
  expect(skippedVersion).toBeNull()
  await expect(page.getByRole('button', { name: 'Skip this version', exact: true })).toBeVisible()
  await expect(page.locator('#updates').getByRole('button', { name: 'View release notes', exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Check for updates', exact: true }).click()
  await expect(page.getByRole('button', { name: 'Check for updates', exact: true })).toBeEnabled()
  await expect(notificationTitle).toHaveCount(0)
  await expect(topCenterToaster).toContainText('Stravia 1.2.0 is available.')

  await page.goto('/')
  await expect(notificationTitle).toHaveCount(1)
  await expect(page.getByRole('button', { name: 'Download update' })).toHaveCount(0)
  await page.getByRole('button', { name: 'View release notes' }).click()
  const notesDialog = page.getByRole('dialog', { name: 'Stravia 1.2.0 release notes' })
  await expect(notesDialog).toBeVisible()
  await expect(notesDialog).toContainText('Read bilingual release notes directly in Stravia.')
  await notesDialog.getByRole('button', { name: 'View on GitHub', exact: true }).click()
  expect(await page.evaluate(() => sessionStorage.getItem('opened-release-url'))).toBe(releaseUrl)
  await notesDialog.getByRole('button', { name: 'Close', exact: true }).first().click()
  await expect(notesDialog).toBeHidden()
  await page.getByRole('button', { name: 'Skip this version' }).click()
  await expect(page.getByText('A Stravia update is available')).toHaveCount(0)

  await page.goto('/settings')
  await expect(page.getByRole('heading', { name: 'Updates' })).toBeVisible()
  await expect(page.getByText('1.2.0', { exact: true })).toBeVisible()
  await expect(page.getByText('Automatic notifications are skipped for this version.')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Download update' })).toHaveCount(0)
  expect(skippedVersion).toBe('1.2.0')
  await expect(notificationTitle).toHaveCount(0)

  version = '1.3.0'
  await page.goto('/')
  await expect(notificationTitle).toHaveCount(1)
  await expect(notification).toContainText('1.3.0')
  expect(skippedVersion).toBe('1.2.0')
})

test('cached update remains actionable when the latest automatic check fails', async ({ page }) => {
  const releaseUrl = 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v1.2.0'
  const status = {
    current_version: '1.0.0',
    channel: 'release',
    revision: 0,
    check_status: 'error',
    last_success_at: '2026-09-04T00:00:00Z',
    last_failure: {
      code: 'UPDATE_REQUEST_FAILED',
      message: 'Unable to connect to GitHub Releases',
      attempted_at: '2026-09-05T00:00:00Z',
    },
    available_update: {
      version: '1.2.0',
      published_at: '2026-09-04T00:00:00Z',
      release_url: releaseUrl,
      manifest_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/download/v1.2.0/stravia-updater.json',
      download_available: true,
      download_error: null,
    },
    skipped: false,
    download_supported: false,
  }
  await page.route('**/api/v1/updates**', async (route) => {
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ data: status }) })
  })

  await page.goto('/settings')
  const updateAlerts = page.locator('#updates').getByRole('alert')
  await expect(updateAlerts).toHaveCount(1)
  await expect(updateAlerts).toContainText(status.last_failure.message)
  await expect(page.getByText('1.2.0', { exact: true })).toBeVisible()
  await expect(page.locator('#updates').getByRole('button', { name: 'View release notes' })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Download update' })).toHaveCount(0)
})

for (const locale of ['en-US', 'zh-CN']) {
  test(`disabled update checks show one status and no controls to retry (${locale})`, async ({ page }) => {
    const technicalMessage = 'Production update checks are disabled in debug and test builds'
    await page.addInitScript((locale) => localStorage.setItem('stravia-locale', locale), locale)
    await page.route('**/api/v1/updates**', async (route) => {
      await route.fulfill({
        json: {
          data: {
            current_version: '0.1.5',
            channel: 'release',
            revision: 0,
            check_status: 'error',
            last_success_at: null,
            last_failure: {
              code: 'UPDATE_CHECK_DISABLED',
              message: technicalMessage,
              attempted_at: '2026-09-05T00:00:00Z',
            },
            available_update: null,
            skipped: false,
            download_supported: false,
          },
        },
      })
    })

    await page.goto('/settings')
    const updates = page.locator('#updates')
    // 开发版只说明一次“不支持在线检查更新”：没有失效的检查按钮、失败记录或代理开关。
    await expect(updates.getByRole('status')).toHaveCount(1)
    await expect(updates.getByRole('status')).toBeVisible()
    await expect(updates.getByRole('button')).toHaveCount(0)
    await expect(updates.getByRole('switch')).toHaveCount(0)
    await expect(updates.getByRole('alert')).toHaveCount(0)
    await expect(updates).not.toContainText(technicalMessage)
  })
}

test('switching update channel persists choice, refreshes silently, and retries after save failure', async ({
  page,
}) => {
  await prepareApp(page)
  let channel: 'release' | 'beta' = 'release'
  let failNextChannelSave = false
  const channelPutBodies: Array<{ channel: string }> = []
  let checkCount = 0

  let revision = 0
  await page.route('**/api/v1/updates**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/updates/channel' && request.method() === 'PUT') {
      const payload: unknown = request.postDataJSON()
      const nextChannel =
        payload &&
        typeof payload === 'object' &&
        'channel' in payload &&
        (payload.channel === 'release' || payload.channel === 'beta')
          ? payload.channel
          : null
      expect(nextChannel).not.toBeNull()
      if (!nextChannel) return
      channelPutBodies.push({ channel: nextChannel })
      if (failNextChannelSave) {
        failNextChannelSave = false
        await route.fulfill({ status: 500, json: { code: 'UPDATE_STATE_UNAVAILABLE', error: 'storage busy' } })
        return
      }
      revision++
      channel = nextChannel
      await route.fulfill({
        json: {
          data: {
            current_version: '0.7.6',
            channel,
            revision,
            check_status: 'idle',
            last_success_at: null,
            last_failure: null,
            available_update: null,
            skipped: false,
            download_supported: false,
          },
        },
      })
      return
    }
    if (path === '/updates/check') checkCount += 1
    await route.fulfill({
      json: {
        data: {
          current_version: '0.7.6',
          channel,
          revision,
          check_status: channel === 'beta' ? 'available' : 'up-to-date',
          last_success_at: '2026-11-25T00:00:00Z',
          last_failure: null,
          available_update:
            channel === 'beta'
              ? {
                  version: '0.8.0-beta.1',
                  published_at: '2026-11-25T00:00:00Z',
                  release_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v0.8.0-beta.1',
                  manifest_url: 'https://updater.stravia.cn/api/v1/releases/v0.8.0-beta.1/manifest.json',
                  download_available: true,
                  download_error: null,
                }
              : null,
          skipped: false,
          download_supported: false,
        },
      },
    })
  })

  await page.goto('/settings')
  const channelGroup = page.locator('#update-channel')
  const releaseOption = channelGroup.getByRole('radio', { name: 'Release', exact: true })
  const betaOption = channelGroup.getByRole('radio', { name: 'Beta', exact: true })
  await expect(releaseOption).toHaveAttribute('aria-checked', 'true')
  await expect(betaOption).toHaveAttribute('aria-checked', 'false')
  const checksBeforeSwitch = checkCount

  await betaOption.click()
  await expect(betaOption).toHaveAttribute('aria-checked', 'true')
  await expect(releaseOption).toHaveAttribute('aria-checked', 'false')
  await expect(page.locator('#updates').getByText('0.8.0-beta.1', { exact: true })).toBeVisible()
  expect(channelPutBodies).toEqual([{ channel: 'beta' }])
  expect(checkCount).toBeGreaterThan(checksBeforeSwitch)
  await expect(page.locator('[data-sonner-toast]')).toHaveCount(0)

  failNextChannelSave = true
  await releaseOption.click()
  await expect(betaOption).toHaveAttribute('aria-checked', 'true')
  await expect(releaseOption).toHaveAttribute('aria-checked', 'false')
  const failure = page.locator('#updates').getByRole('alert')
  await expect(failure).toContainText('Could not save the update channel.')
  await failure.getByRole('button', { name: 'Retry' }).click()
  await expect(releaseOption).toHaveAttribute('aria-checked', 'true')
  await expect(betaOption).toHaveAttribute('aria-checked', 'false')
  await expect(page.locator('#updates').getByRole('alert')).toHaveCount(0)
  await expect(page.locator('#updates').getByText('0.8.0-beta.1', { exact: true })).toHaveCount(0)
})

test('switching a prerelease installation to Release explains waiting for next stable without downgrading', async ({
  page,
}) => {
  await prepareApp(page)
  let channel: 'release' | 'beta' = 'beta'

  let revision = 0
  await page.route('**/api/v1/updates**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    if (path === '/updates/channel' && request.method() === 'PUT') {
      const payload: unknown = request.postDataJSON()
      if (
        payload &&
        typeof payload === 'object' &&
        'channel' in payload &&
        (payload.channel === 'release' || payload.channel === 'beta')
      ) {
        revision++
        channel = payload.channel
      }
    }
    await route.fulfill({
      json: {
        data: {
          current_version: '0.8.0-beta.1',
          channel,
          revision,
          check_status: 'up-to-date',
          last_success_at: '2026-11-25T00:00:00Z',
          last_failure: null,
          available_update: null,
          skipped: false,
          download_supported: false,
        },
      },
    })
  })

  await page.goto('/settings')
  const updates = page.locator('#updates')
  const channelGroup = page.locator('#update-channel')
  const releaseOption = channelGroup.getByRole('radio', { name: 'Release', exact: true })
  const betaOption = channelGroup.getByRole('radio', { name: 'Beta', exact: true })
  await expect(betaOption).toHaveAttribute('aria-checked', 'true')
  await expect(updates).not.toContainText("won't downgrade automatically")

  await releaseOption.click()
  await expect(releaseOption).toHaveAttribute('aria-checked', 'true')
  await expect(updates).toContainText("won't downgrade automatically")

  await betaOption.click()
  await expect(betaOption).toHaveAttribute('aria-checked', 'true')
  await expect(updates).not.toContainText("won't downgrade automatically")
})

const credentialCatalog: CredentialRuleCatalog = {
  prefilter: 'contains(text, "test_")',
  filter: 'len(secret) > 8',
  rules: Array.from({ length: 35 }, (_, index) => ({
    id: `fixture-rule-${index}`,
    enabled: true,
    name: `Fixture credential ${index}`,
    target: 'Fixture API credentials',
    description: 'Detects test-only API credentials with local context.',
    regex: 'test_[A-Za-z0-9]+',
    path: index === 34 ? '^\\.env$' : null,
    secret_group: 0,
    keywords: ['test_'],
    filter: 'secret != "test_example"',
    components:
      index === 34
        ? [
            { id: 'fixture-rule-0', within: '5L', optional: false },
            { id: 'fixture-rule-1', within: '7L,200C', optional: true },
          ]
        : [],
    skip_report: index === 34,
    specificity: 10,
    confidence: 'high',
  })),
}

test('credential protection table keeps its header above the draggable body scrollbar', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 })
  await page.route('**/api/v1/reversible-redaction/rules', (route) =>
    route.fulfill({ json: { data: credentialCatalog } }),
  )
  await page.route('**/api/v1/reversible-redaction/discoveries?**', (route) =>
    route.fulfill({ json: { data: { items: [], next_cursor: null } satisfies CredentialDiscoveryPage } }),
  )
  await page.goto('/reversible-redaction')
  await page.getByRole('tab', { name: /Current rules/ }).click()
  const table = page.getByRole('table')
  await expect(table.getByRole('button', { name: /Fixture credential 0/ })).toBeVisible()
  const header = table.locator('thead')
  const scrollArea = page.locator('[data-slot="data-table-viewport"]')
  const viewport = scrollArea.locator('[data-scroll-area-viewport]')
  const main = page.getByRole('main')
  const paginator = page.locator('[data-slot="data-table-paginator"]')
  // 规则区占满窗口剩余高度：任何窗口高度下分页器都贴在工作区底部（只隔着外框边线与分页器内边距），表体内部滚动。
  for (const height of [800, 1039]) {
    await page.setViewportSize({ width: 1280, height })
    await expect
      .poll(async () => {
        const mainBox = (await main.boundingBox())!
        const paginatorBox = (await paginator.boundingBox())!
        const bottomGap = mainBox.y + mainBox.height - paginatorBox.y - paginatorBox.height
        return bottomGap >= 0 && bottomGap <= 40
      })
      .toBe(true)
  }
  await page.setViewportSize({ width: 1280, height: 800 })
  const bar = scrollArea.locator('[data-scroll-area-scrollbar][data-orientation="vertical"]')
  const thumb = bar.locator('[data-scroll-area-thumb]')
  await expect(thumb).toBeVisible()
  const headerBefore = (await header.boundingBox())!
  await expect.poll(async () => (await bar.boundingBox())!.y).toBeCloseTo(headerBefore.y + headerBefore.height, 0)
  // 表格贴着工作区外框：滚动条叠在表体右缘之内，不越过外框边线。
  await expect
    .poll(async () => {
      const viewportBox = (await viewport.boundingBox())!
      const barBox = (await bar.boundingBox())!
      return viewportBox.x + viewportBox.width - (barBox.x + barBox.width)
    })
    .toBeGreaterThanOrEqual(-0.5)
  const thumbBox = (await thumb.boundingBox())!
  await page.mouse.move(thumbBox.x + thumbBox.width / 2, thumbBox.y + thumbBox.height / 2)
  await page.mouse.down()
  await page.mouse.move(thumbBox.x + thumbBox.width / 2, thumbBox.y + thumbBox.height / 2 + 80, { steps: 8 })
  await page.mouse.up()
  await expect.poll(() => viewport.evaluate((element) => element.scrollTop)).toBeGreaterThan(0)
  expect((await header.boundingBox())!.y).toBeCloseTo(headerBefore.y, 0)
  await expect(table.getByRole('button', { name: /Fixture credential 0$/ })).not.toBeInViewport()
})

for (const locale of ['en-US', 'zh-CN']) {
  test(`credential protection browsing and manual testing work without enabling protection (${locale})`, async ({
    page,
  }) => {
    const zh = locale === 'zh-CN'
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    const submitted: string[] = []
    const cursors: Array<string | null> = []
    await page.route('**/api/v1/reversible-redaction/**', async (route) => {
      const url = new URL(route.request().url())
      if (url.pathname.endsWith('/rules')) {
        await route.fulfill({ json: { data: credentialCatalog } })
      } else if (url.pathname.endsWith('/discoveries')) {
        const cursor = url.searchParams.get('cursor')
        cursors.push(cursor)
        await route.fulfill({
          json: {
            data: {
              items: [
                {
                  id: cursor ? '200.0' : '100.0',
                  created_at: 1_788_854_400_000,
                  interaction_id: cursor ? 'interaction-second' : 'interaction-atlas',
                  run_id: 'run-atlas',
                  api_key_name: cursor ? 'Second fixture key' : 'Fixture key',
                  rule_sets: ['builtin'],
                  rule_ids: ['fixture-rule-0', 'fixture-rule-1'],
                  hits: [
                    { rule_id: 'fixture-rule-0', source_type: 'user_message', latest_input: true },
                    { rule_id: 'fixture-rule-0', source_type: 'tool_arguments' },
                    { rule_id: 'fixture-rule-1', source_type: 'tool_result' },
                  ],
                  omitted_hits: 0,
                  linkable: true,
                },
              ],
              next_cursor: cursor ? null : 'next-fixture',
            },
          },
        })
      } else if (url.pathname.endsWith('/custom-rules')) {
        await route.fulfill({ json: { data: [] } })
      } else {
        expect(route.request().method()).toBe('POST')
        expect(url.search).toBe('')
        const { text } = route.request().postDataJSON() as { text: string }
        submitted.push(text)
        const start = text.indexOf('test_credential')
        await route.fulfill({
          json: {
            data: {
              matches:
                start < 0
                  ? []
                  : [
                      {
                        rule_id: 'fixture-rule-0',
                        start,
                        end: start + 15,
                        start_line: 2,
                        start_column: 3,
                        end_line: 2,
                        end_column: 18,
                      },
                    ],
            },
          },
        })
      }
    })
    await page.goto('/reversible-redaction')
    await expect(page.getByRole('heading', { level: 1, name: zh ? '凭据保护' : 'Credential Protection' })).toBeVisible()
    await expect(page.locator('a[href="/admin/features"][aria-current="page"]')).toContainText(
      zh ? '全局默认配置' : 'Global defaults',
    )
    await expect(page.getByRole('switch')).not.toBeChecked()
    const tabBar = page.getByRole('tablist')
    await expect.poll(() => tabBar.evaluate((element) => element.scrollHeight <= element.clientHeight)).toBe(true)
    const search = page.locator('#credential-rule-search')
    await expect(page.getByRole('textbox', { name: zh ? '待测文本' : 'Text to test' })).toHaveCount(0)
    // 命中记录是第一个也是默认的页签：每行是一次新建映射，字段为时间、密钥、规则集、创建规则与命中。
    await expect(page.getByRole('tab').first()).toHaveText(zh ? /命中记录/ : /Hit records/)
    const record = page.getByRole('row').filter({ has: page.getByRole('cell', { name: 'Fixture key', exact: true }) })
    const chipRule = zh ? 'Fixture credential 0 出现在' : 'Fixture credential 0 found in'
    await expect(record.getByRole('cell').nth(2)).toContainText(zh ? '内置' : 'Built-in')
    await expect(record.getByRole('cell').nth(3)).toContainText('Fixture credential 0')
    await expect(record.getByRole('cell').nth(3)).toContainText('Fixture credential 1')
    const hitsCell = record.getByRole('cell').nth(4)
    await expect(hitsCell.getByRole('listitem')).toHaveCount(3)
    await expect(
      hitsCell.getByRole('button', { name: `${chipRule} ${zh ? '用户消息' : 'User message'}` }),
    ).toBeVisible()
    await expect(
      hitsCell.getByRole('button', { name: `${chipRule} ${zh ? '工具参数' : 'Tool arguments'}` }),
    ).toBeVisible()
    await expect(
      hitsCell.getByRole('button', {
        name: `Fixture credential 1 ${zh ? '出现在' : 'found in'} ${zh ? '工具结果' : 'Tool result'}`,
      }),
    ).toBeVisible()
    // 第二页随滚动自动加载，不再有「加载更多」按钮。
    await expect(page.getByRole('row').filter({ hasText: 'Second fixture key' })).toBeVisible()
    expect(cursors).toEqual([null, 'next-fixture'])
    await page.getByRole('tab', { name: new RegExp(zh ? '现有规则' : 'Current rules') }).click()
    await expect(page.getByRole('button', { name: /Fixture credential 34/ })).toHaveCount(0)
    await page.getByRole('button', { name: zh ? '末页' : 'Last page', exact: true }).click()
    await expect(page.getByRole('button', { name: /Fixture credential 34/ })).toBeVisible()
    await search.fill('fixture-rule-34')
    const rule = page.getByRole('button', { name: /Fixture credential 34/ })
    await rule.focus()
    await page.keyboard.press('Enter')
    await expect(page.getByText('test_[A-Za-z0-9]+', { exact: true })).toBeVisible()
    const inspector = page.getByRole('dialog')
    await expect(inspector.getByRole('region', { name: zh ? '排除条件' : 'Exclusions' })).toContainText(
      'secret != "test_example"',
    )
    await expect(inspector.getByRole('region', { name: zh ? '路径限制' : 'Path restriction' })).toContainText(
      '^\\.env$',
    )
    const components = inspector.getByRole('region', { name: zh ? '组合匹配' : 'Combined match' })
    await expect(components.getByRole('listitem').filter({ hasText: 'Fixture credential 0' })).toContainText(
      zh ? '前后 4 行内' : 'Within 4 lines before or after',
    )
    await expect(components.getByRole('listitem').filter({ hasText: 'Fixture credential 0' })).toContainText(
      zh ? '必需' : 'Required',
    )
    await expect(components.getByRole('listitem').filter({ hasText: 'Fixture credential 1' })).toContainText(
      zh
        ? '前后 6 行内 · 当主规则匹配在同一行内时，前后 200 字节范围内'
        : 'Within 6 lines before or after · Within 200 bytes before or after the main match when it stays on a single line',
    )
    await expect(components.getByRole('listitem').filter({ hasText: 'Fixture credential 1' })).toContainText(
      zh ? '可选' : 'Optional',
    )
    await inspector.getByRole('button', { name: zh ? '规则参数' : 'Rule parameters' }).click()
    await expect(
      inspector.getByRole('definition').filter({ hasText: zh ? '仅作组合条件' : 'Combined match only' }),
    ).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await search.fill('')
    await page.getByRole('tab', { name: zh ? '匹配测试' : 'Matching test', exact: true }).click()
    const input = page.getByRole('textbox', { name: zh ? '待测文本' : 'Text to test' })
    const text = '说明😀\n前缀test_credential 后文'
    await input.fill(text)
    expect(submitted).toEqual([])
    await page.getByRole('button', { name: zh ? '测试匹配' : 'Test matching', exact: true }).click()
    await expect(page.getByRole('status').filter({ hasText: zh ? '命中 1 处' : '1 matches' })).toBeVisible()
    expect(submitted).toEqual([text])
    const result = page.getByRole('button', { name: /Fixture credential 0.*(?:Line|第)/ })
    await result.focus()
    await page.keyboard.press('Enter')
    expect(
      await input.evaluate((element: HTMLTextAreaElement) =>
        element.value.slice(element.selectionStart, element.selectionEnd),
      ),
    ).toBe('test_credential')
    await input.fill('ordinary test text')
    await expect(result).toHaveCount(0)
    await page.getByRole('button', { name: zh ? '测试匹配' : 'Test matching', exact: true }).click()
    await expect(
      page.getByRole('status').filter({ hasText: zh ? '未匹配到现有规则' : 'No existing rule matched' }),
    ).toBeVisible()
    await page.getByRole('button', { name: zh ? '清空输入与结果' : 'Clear input and results' }).click()
    await expect(input).toHaveValue('')
    await expect(
      page.getByRole('status').filter({ hasText: zh ? '未匹配到现有规则' : 'No existing rule matched' }),
    ).toHaveCount(0)
    for (const width of [500, 320]) {
      await page.setViewportSize({ width, height: 900 })
      await expect.poll(() => tabBar.evaluate((el) => el.scrollHeight <= el.clientHeight)).toBe(true)
      const overflow = await tabBar.evaluate((el) => el.scrollWidth - el.clientWidth)
      if (!zh && width === 320) expect(overflow).toBeGreaterThan(0)
      else expect(overflow).toBe(0)
      await expect(tabBar.getByRole('tab', { selected: true })).toBeInViewport({ ratio: 1 })
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
    }
  })
}

test('credential protection distinguishes failed saves, unavailable observations and failed tests', async ({
  page,
}) => {
  let saved = 'false'
  let rejectSave = true
  let saveAttempts = 0
  let releaseSave!: () => void
  const pendingSave = new Promise<void>((resolve) => {
    releaseSave = resolve
  })
  let unavailable = true
  let rejectTest = true
  await page.route('**/api/v1/settings/reversible_redaction_enabled', async (route) => {
    if (route.request().method() === 'PUT') {
      saveAttempts++
      if (saveAttempts === 1) await pendingSave
      if (rejectSave) {
        await route.fulfill({ status: 503, json: { error: 'Fixture save unavailable' } })
        return
      }
      saved = String(route.request().postDataJSON().setting.value)
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.route('**/api/v1/reversible-redaction/**', async (route) => {
    const path = new URL(route.request().url()).pathname
    if (path.endsWith('/test')) {
      await route.fulfill(
        rejectTest ? { status: 503, json: { error: 'Fixture detector failure' } } : { json: { data: { matches: [] } } },
      )
    } else if (unavailable) {
      await route.fulfill({ status: 503, json: { error: 'Fixture observation unavailable' } })
    } else if (path.endsWith('/rules')) {
      await route.fulfill({ json: { data: credentialCatalog } })
    } else if (path.endsWith('/custom-rules')) {
      await route.fulfill({ json: { data: [] } })
    } else {
      await route.fulfill({ json: { data: { items: [], next_cursor: null } } })
    }
  })
  await page.goto('/reversible-redaction')
  const toggle = page.getByRole('switch')
  await expect(toggle).not.toBeChecked()
  await toggle.click()
  await expect.poll(() => saveAttempts).toBe(1)
  await expect(toggle).toBeDisabled()
  await expect(toggle).not.toBeChecked()
  await toggle.click({ force: true })
  expect(saveAttempts).toBe(1)
  releaseSave()
  const saveError = page.getByRole('alert').filter({ hasText: 'The request failed.' })
  await expect(saveError).toBeVisible()
  await expect(toggle).not.toBeChecked()
  await expect(toggle).toBeEnabled()
  await page.getByRole('tab', { name: 'Matching test', exact: true }).click()
  await expect(saveError).toBeVisible()
  await page.getByRole('tab', { name: /Current rules/ }).click()
  rejectSave = false
  await toggle.click()
  await expect(toggle).toBeChecked()
  await expect(toggle).toBeEnabled()
  await expect(saveError).toHaveCount(0)
  expect(saveAttempts).toBe(2)
  expect(saved).toBe('true')
  const catalog = page.getByRole('region', { name: 'Current rules' })
  const timeline = page.getByRole('region', { name: 'Hit records' })
  await expect(catalog.getByRole('alert')).toContainText('Rules could not be loaded.', { timeout: 15_000 })
  unavailable = false
  await catalog.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(page.locator('#credential-rule-search')).toBeVisible()
  await page.getByRole('tab', { name: 'Hit records', exact: true }).click()
  await expect(timeline.getByRole('alert').filter({ hasText: 'Hit records are unavailable.' })).toBeVisible()
  await expect(timeline.getByText('No credential mappings were created in this period.', { exact: false })).toHaveCount(
    0,
  )
  for (const button of (await timeline.getByRole('button', { name: 'Retry', exact: true }).all()).reverse())
    await button.click()
  await expect(
    timeline.getByText('No credential mappings were created in this period.', { exact: false }),
  ).toBeVisible()
  await expect(timeline.getByRole('alert')).toHaveCount(0)
  await page.getByRole('tab', { name: 'Matching test', exact: true }).click()
  await page.getByRole('textbox', { name: 'Text to test', exact: true }).fill('test_credential')
  await page.getByRole('button', { name: 'Test matching', exact: true }).click()
  await expect(page.getByRole('alert').filter({ hasText: 'Matching test failed.' })).toBeVisible()
  await expect(page.getByRole('status').filter({ hasText: 'No existing rule matched' })).toHaveCount(0)
  rejectTest = false
  await page.getByRole('button', { name: 'Test matching', exact: true }).click()
  await expect(page.getByRole('status').filter({ hasText: 'No existing rule matched' })).toBeVisible()
  await page.reload()
  await expect(toggle).toBeChecked()
  expect(saveAttempts).toBe(2)
})

test('credential protection separates setting load failure from invalid rules and empty observations', async ({
  page,
}) => {
  let settingsUnavailable = true
  await page.route('**/api/v1/settings/reversible_redaction_enabled', async (route) => {
    await route.fulfill(
      settingsUnavailable
        ? { status: 503, json: { error: 'Fixture settings unavailable' } }
        : { json: { data: settingResponse(route, 'false') } },
    )
  })
  await page.route('**/api/v1/reversible-redaction/**', async (route) => {
    const pathname = new URL(route.request().url()).pathname
    const rules = pathname.endsWith('/rules') && !pathname.endsWith('/custom-rules')
    await route.fulfill({
      json: {
        data: rules
          ? { rules: [], prefilter: '', filter: '' }
          : pathname.endsWith('/custom-rules')
            ? []
            : { items: [], next_cursor: null },
      },
    })
  })
  await page.goto('/reversible-redaction')
  await expect(
    page.getByRole('alert').filter({ hasText: 'Credential protection settings could not be loaded.' }),
  ).toBeVisible({ timeout: 15_000 })
  await expect(page.getByRole('switch')).toBeDisabled()
  await expect(page.getByText('No credential mappings were created in this period.', { exact: false })).toBeVisible()
  await page.getByRole('tab', { name: /Current rules/ }).click()
  await expect(page.getByRole('tabpanel').getByRole('alert')).toContainText('Rules could not be loaded.')
  settingsUnavailable = false
  await page
    .getByRole('region')
    .filter({ hasText: 'Credential protection settings could not be loaded.' })
    .getByRole('button', { name: 'Retry', exact: true })
    .click()
  await expect(page.getByRole('switch')).toBeEnabled()
  await expect(page.getByRole('switch')).not.toBeChecked()
})

const discardDialog = (page: Page) => page.getByRole('alertdialog', { name: 'Discard unsaved changes?' })

test('a settings Sheet closes freely when clean and confirms before discarding a draft', async ({ page }) => {
  let saved = { proxies: [{ id: 'proxy-1', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }
  const writes: unknown[] = []
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', async (route) => {
    if (route.request().method() === 'PUT') {
      writes.push(route.request().postDataJSON())
      saved = route.request().postDataJSON().setting.value
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.goto('/settings?view=network')
  const proxySection = page.locator('#proxy')
  const sheet = page.getByRole('dialog', { name: 'Edit proxy' })
  const url = page.locator('#proxy-url')
  const openEditProxy = async () => {
    await proxySection.getByRole('button', { name: 'More actions', exact: true }).click()
    await page.getByRole('menuitem', { name: 'Edit', exact: true }).click()
  }

  // No draft: Escape closes without asking.
  await openEditProxy()
  await expect(sheet).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(sheet).toHaveCount(0)
  await expect(discardDialog(page)).toHaveCount(0)

  // Draft: Escape asks; keeping the draft leaves the Sheet and the text untouched.
  await openEditProxy()
  await url.fill('socks5h://127.0.0.1:1080')
  await page.keyboard.press('Escape')
  await expect(discardDialog(page)).toBeVisible()
  await discardDialog(page).getByRole('button', { name: 'Keep editing' }).click()
  await expect(discardDialog(page)).toHaveCount(0)
  await expect(sheet).toBeVisible()
  await expect(url).toHaveValue('socks5h://127.0.0.1:1080')

  // Cancel goes through the same confirmation; discarding closes and reopening starts from the saved value.
  await sheet.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(discardDialog(page)).toBeVisible()
  await discardDialog(page).getByRole('button', { name: 'Discard changes' }).click()
  await expect(sheet).toHaveCount(0)
  expect(writes).toHaveLength(0)
  await openEditProxy()
  await expect(url).toHaveValue('http://127.0.0.1:7890')

  // Reverting the draft by hand makes it clean again.
  await url.fill('http://127.0.0.1:1')
  await url.fill('http://127.0.0.1:7890')
  await page.keyboard.press('Escape')
  await expect(sheet).toHaveCount(0)
  await expect(discardDialog(page)).toHaveCount(0)
})

test('a settings Sheet is locked while saving and closes without asking after a successful save', async ({ page }) => {
  let saved = { proxies: [{ id: 'proxy-1', name: 'Tokyo', url: 'http://127.0.0.1:7890' }] }
  let release: (() => void) | undefined
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.route('**/api/v1/settings/outbound_proxy', async (route) => {
    if (route.request().method() === 'PUT') {
      const deferred = Promise.withResolvers<void>()
      release = deferred.resolve
      await deferred.promise
      saved = route.request().postDataJSON().setting.value
    }
    await route.fulfill({ json: { data: settingResponse(route, saved) } })
  })
  await page.goto('/settings?view=network')
  const sheet = page.getByRole('dialog', { name: 'Edit proxy' })
  await page.locator('#proxy').getByRole('button', { name: 'More actions', exact: true }).click()
  await page.getByRole('menuitem', { name: 'Edit', exact: true }).click()
  await page.locator('#proxy-url').fill('http://127.0.0.1:9999')
  await sheet.getByRole('button', { name: 'Save proxy', exact: true }).click()
  await expect.poll(() => release !== undefined).toBe(true)
  await page.keyboard.press('Escape')
  await expect(sheet).toBeVisible()
  await expect(discardDialog(page)).toHaveCount(0)
  release?.()
  await expect(sheet).toHaveCount(0)
  await expect(discardDialog(page)).toHaveCount(0)
  await expect(page.locator('#proxy')).toContainText('http://127.0.0.1:9999')
})

test('switching settings groups with a dirty inline input asks first and stays quiet when clean', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  let savedRetention = '7'
  await page.route('**/api/v1/settings/log_retention_days', async (route) => {
    if (route.request().method() === 'PUT') {
      savedRetention = String(route.request().postDataJSON().setting.value)
      return route.fulfill({ json: { data: settingResponse(route) } })
    }
    await route.fulfill({ json: { data: settingResponse(route, savedRetention) } })
  })
  await page.route('**/api/v1/settings/outbound-proxy/system', (route) =>
    route.fulfill({ json: { data: { source: 'os', detected_url: null } } }),
  )
  await page.goto('/settings?view=data')
  const nav = page.getByRole('navigation', { name: 'Settings sections' })
  const retention = page.locator('#log-retention')

  // Clean: no prompt.
  await nav.getByRole('link', { name: 'Network' }).click()
  await expect(page).toHaveURL(/view=network$/)
  await expect(discardDialog(page)).toHaveCount(0)
  await nav.getByRole('link', { name: 'Data' }).click()
  await expect(page).toHaveURL(/view=data$/)

  // Dirty: the switch is held until the draft is discarded; keeping it leaves group and text unchanged.
  await retention.fill('30')
  await nav.getByRole('link', { name: 'Network' }).click()
  await expect(discardDialog(page)).toBeVisible()
  await expect(page).toHaveURL(/view=data$/)
  await discardDialog(page).getByRole('button', { name: 'Keep editing' }).click()
  await expect(page).toHaveURL(/view=data$/)
  await expect(retention).toHaveValue('30')

  await nav.getByRole('link', { name: 'Network' }).click()
  await discardDialog(page).getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/view=network$/)
  await expect(page.getByRole('heading', { level: 2, name: 'Proxy' })).toBeVisible()

  // The discarded draft is gone, and leaving the page is guarded the same way once dirty again.
  await nav.getByRole('link', { name: 'Data' }).click()
  await expect(retention).toHaveValue('7')
  await retention.fill('14')
  await page.getByRole('navigation', { name: 'Primary navigation' }).getByRole('link', { name: 'Models' }).click()
  await expect(discardDialog(page)).toBeVisible()
  await expect(page).toHaveURL(/\/settings\?view=data$/)
  await discardDialog(page).getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/\/models$/)

  // Saving clears the draft: nothing to confirm afterwards.
  await page.goto('/settings?view=data')
  await retention.fill('14')
  await retention.press('Enter')
  await expect(page.locator('#logs').getByRole('status')).toHaveText('Saved')
  await nav.getByRole('link', { name: 'Network' }).click()
  await expect(page).toHaveURL(/view=network$/)
  await expect(discardDialog(page)).toHaveCount(0)
})

test('platform task model setting supports configure, unavailable recovery, clear, and failed save', async ({
  page,
}) => {
  const routes = [
    { id: 'route-fast-id', model_id: 'fast-chat', display_name: 'Fast Chat' },
    { id: 'route-smart-id', model_id: 'smart-chat', display_name: 'Smart Chat' },
  ]
  let current = {
    route_id: null as string | null,
    status: 'unset' as 'unset' | 'available' | 'unavailable',
    route: null as (typeof routes)[number] | null,
    eligible_routes: routes,
  }
  let rejectNextSave = false
  const writes: (string | null)[] = []

  await page.route('**/api/v1/platform-llm', async (route) => {
    if (route.request().method() === 'PUT') {
      if (rejectNextSave) {
        rejectNextSave = false
        return route.fulfill({
          status: 400,
          json: { code: 'platform_llm_route_invalid', error: 'Selected route is no longer eligible' },
        })
      }
      const body = route.request().postDataJSON() as { route_id: string | null }
      writes.push(body.route_id)
      const matched = routes.find((item) => item.id === body.route_id) ?? null
      current = matched
        ? { route_id: matched.id, status: 'available', route: matched, eligible_routes: routes }
        : { route_id: null, status: 'unset', route: null, eligible_routes: routes }
    }
    await route.fulfill({ json: { data: { revision: 1, ...current } } })
  })

  await page.goto('/settings?view=general')
  const section = page.locator('#platform-llm')
  await expect(section).toContainText('Not configured')

  // Configure a model; first attempt fails inline, retry succeeds.
  await section.getByRole('button', { name: /Edit/ }).click()
  const dialog = page.getByRole('dialog', { name: 'Configure platform task model' })
  await dialog.locator('#platform-llm-route').click()
  await page.getByRole('option', { name: /Fast Chat/ }).click()

  rejectNextSave = true
  await dialog.getByRole('button', { name: 'Save' }).click()
  await expect(dialog).toContainText('The configured platform task model is currently unavailable')
  await expect(dialog).toBeVisible()

  await dialog.getByRole('button', { name: 'Save' }).click()
  await expect(dialog).toBeHidden()
  await expect(section).toContainText('Fast Chat')
  await expect(section).toContainText('fast-chat')
  expect(writes).toEqual(['route-fast-id'])

  // Simulate stale/unavailable route on reload, then clear back to unset.
  current = { route_id: 'removed-route-id', status: 'unavailable', route: null, eligible_routes: routes }
  await page.reload()
  await expect(section).toContainText('Unavailable')
  await expect(section).toContainText('removed-route-id')

  await section.getByRole('button', { name: /Edit/ }).click()
  const clearDialog = page.getByRole('dialog', { name: 'Edit platform task model' })
  await clearDialog.getByRole('button', { name: 'Clear model selection' }).click()
  await clearDialog.getByRole('button', { name: 'Save' }).click()
  await expect(clearDialog).toBeHidden()
  await expect(section).toContainText('Not configured')
  expect(writes).toEqual(['route-fast-id', null])
})

test('in-app bilingual release notes switch locale without refetching and mark English-only legacy entries', async ({
  page,
}) => {
  await prepareApp(page)
  let notesRequests = 0

  await page.route('**/api/v1/updates**', async (route) => {
    const pathname = new URL(route.request().url()).pathname
    if (pathname.endsWith('/updates/notes')) {
      notesRequests += 1
      await route.fulfill({
        json: {
          data: {
            current_version: '0.7.8',
            target_version: '0.8.0',
            channel: 'release',
            entries: [
              {
                version: '0.8.0',
                tag_name: 'v0.8.0',
                prerelease: false,
                published_at: '2026-12-01T00:00:00Z',
                release_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v0.8.0',
                format: 'bilingual-v1',
                default_locale: 'en',
                locales: {
                  'zh-CN':
                    '## 更新亮点\n\n本次更新支持在应用内直接查看双语更新说明。\n\n### 新增功能\n\n- **应用内双语更新日志**：升级前直接阅读中文说明。',
                  en: "## Highlights\n\nRead bilingual release notes directly inside Stravia.\n\n### What's New\n\n- **In-App Bilingual Notes**: Inspect user-facing notes before upgrading.",
                },
              },
              {
                version: '0.7.9',
                tag_name: 'v0.7.9',
                prerelease: false,
                published_at: '2026-11-29T00:00:00Z',
                release_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v0.7.9',
                format: 'legacy',
                default_locale: 'en',
                locales: { en: '### Improvements\n\n- Legacy English release summary.' },
              },
            ],
          },
        },
      })
      return
    }
    await route.fulfill({
      json: {
        data: {
          current_version: '0.7.8',
          channel: 'release',
          revision: 0,
          check_status: 'available',
          last_success_at: '2026-12-01T00:00:00Z',
          last_failure: null,
          available_update: {
            version: '0.8.0',
            published_at: '2026-12-01T00:00:00Z',
            release_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v0.8.0',
            manifest_url: 'https://updater.stravia.cn/api/v1/releases/v0.8.0/manifest.json',
            download_available: true,
            download_error: null,
          },
          skipped: true,
          download_supported: false,
        },
      },
    })
  })

  await page.goto('/settings')
  const updates = page.locator('#updates')
  // Settings keeps a compact single-row layout without embedding a scrollable notes box inline.
  await expect(updates).not.toContainText('In-App Bilingual Notes')
  expect(notesRequests).toBe(0)

  // Open bilingual release notes dialog in English.
  await updates.getByRole('button', { name: 'View release notes' }).click()
  const enDialog = page.getByRole('dialog', { name: 'Stravia 0.8.0 release notes' })
  await expect(enDialog).toBeVisible()
  await expect(enDialog).toContainText('Changes from 0.7.8 to 0.8.0.')
  await expect(enDialog).toContainText('In-App Bilingual Notes')
  await expect(enDialog).toContainText('Legacy English release summary.')
  expect(notesRequests).toBe(1)

  // Close dialog, switch UI language to zh-CN, and reopen: cached bilingual entry flips to Chinese
  // without refetching, while legacy entry keeps English content with a Chinese fallback indicator.
  await enDialog.getByRole('button', { name: 'Close', exact: true }).first().click()
  await expect(enDialog).toBeHidden()
  await page.getByRole('button', { name: 'Personal menu' }).click()
  await page.getByRole('menuitem', { name: 'Personal settings' }).click()
  await page.getByRole('radio', { name: '简体中文' }).click()
  await page.goBack()
  await updates.getByRole('button', { name: '查看发行说明' }).click()
  const zhDialog = page.getByRole('dialog', { name: 'Stravia 0.8.0 更新说明' })
  await expect(zhDialog).toBeVisible()
  await expect(zhDialog).toContainText('从 0.7.8 到 0.8.0 的变更内容。')
  await expect(zhDialog).toContainText('应用内双语更新日志')
  await expect(zhDialog).toContainText('Legacy English release summary.')
  await expect(zhDialog).toContainText('仅提供英文')
  expect(notesRequests).toBe(1)
})

test('signing in via /login loads current version before navigating to Settings', async ({ page }) => {
  let authenticated = false
  const { promise: checkDeferred, resolve: releaseCheck } = Promise.withResolvers<void>()
  const updateRequests: string[] = []

  await page.route('**/api/v1/auth/state', async (route) => {
    await route.fulfill({
      json: {
        mode: 'server',
        authenticated,
        setup_authorized: false,
        username: authenticated ? 'playwright-admin' : null,
      },
    })
  })
  await page.route('**/api/v1/auth/refresh', async (route) => {
    await route.fulfill({ status: 401, json: { error: 'Unauthorized' } })
  })
  await page.route('**/api/v1/auth/login', async (route) => {
    authenticated = true
    await route.fulfill({
      json: {
        data: { username: 'playwright-admin', access_expires_at: 4_102_444_800, session_expires_at: 4_102_444_800 },
      },
    })
  })
  await page.route('**/api/v1/updates**', async (route) => {
    const pathname = new URL(route.request().url()).pathname
    updateRequests.push(`${route.request().method()} ${pathname}`)
    if (pathname.endsWith('/updates/check')) {
      await checkDeferred
      await route.fulfill({
        json: {
          data: {
            current_version: '0.7.9',
            channel: 'release',
            revision: 0,
            check_status: 'up-to-date',
            last_success_at: '2026-12-01T00:00:00Z',
            last_failure: null,
            available_update: null,
            skipped: false,
            download_supported: false,
          },
        },
      })
      return
    }
    await route.fulfill({
      json: {
        data: {
          current_version: '0.7.9',
          channel: 'release',
          revision: 0,
          check_status: 'idle',
          last_success_at: null,
          last_failure: null,
          available_update: null,
          skipped: false,
          download_supported: false,
        },
      },
    })
  })

  await page.goto('/login')
  await expect(page.getByRole('heading', { level: 1, name: 'Sign in to Stravia' })).toBeVisible()
  expect(updateRequests).toEqual([])

  await page.getByLabel('Username').fill('playwright-admin')
  await page.getByLabel('Password', { exact: true }).fill('secret-password')
  await page.getByRole('button', { name: 'Sign in', exact: true }).click()
  // Keep the authenticated layout mounted through the global workspace switch.
  await expect(page.getByRole('button', { name: 'Personal menu' })).toBeVisible()
  await page.locator('nav a[href="/admin"]').click()
  await page.locator('nav a[href="/admin/settings"]').click()
  await expect(page).toHaveURL(/\/admin\/settings$/)

  const updates = page.locator('#updates')
  await expect(updates.getByText('0.7.9', { exact: true })).toBeVisible()
  await expect(updates.getByText('–', { exact: true })).toHaveCount(0)
  await expect(page.locator('#update-channel').getByRole('radio', { name: 'Release', exact: true })).toBeEnabled()

  releaseCheck()
  await expect(updates.getByText('Up to date', { exact: true })).toBeVisible()
})
