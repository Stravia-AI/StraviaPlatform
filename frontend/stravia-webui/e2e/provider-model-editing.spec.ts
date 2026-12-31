import { settingResponse } from './prepare-app'
import { expect, test, type Page, type Route } from '@playwright/test'

import type { ProviderModelDetail, ProviderModelSummary } from '../src/lib/types'
import { prepareApp, routePage } from './prepare-app'

const providerId = 'editing-provider'
const basePath = `/providers/${providerId}`
const timestamp = '2026-09-01T00:00:00Z'

function deferred() {
  let resolve!: () => void
  const promise = new Promise<void>((done) => {
    resolve = done
  })
  return { promise, resolve }
}

function model(id: string, name: string): ProviderModelDetail & ProviderModelSummary {
  return {
    id,
    name,
    available: true,
    source_kind: 'manual',
    snapshot_state: { type: 'edited', source: null },
    pinned_fields: [],
    restorable_fields: [],
    selection_policy: 'auto',
    specification: { limit: { context: 128000 }, modalities: null },
    revision: 1,
    metadata: { id, name, description: `${name} specification`, limit: { context: 128000 } },
    extensions: {},
    created_at: timestamp,
    updated_at: timestamp,
  }
}

function applyChanges(detail: Detail, changes: Record<string, unknown>): Detail {
  const metadata = structuredClone(detail.metadata)
  if ('name' in changes) metadata.name = changes.name as string | null
  if ('description' in changes) metadata.description = changes.description as string | null
  for (const key of ['context', 'output'] as const) {
    if (`limit.${key}` in changes)
      metadata.limit = { ...metadata.limit, [key]: changes[`limit.${key}`] as number | null }
  }
  if ('reasoning_efforts' in changes) metadata.reasoning_efforts = changes.reasoning_efforts as string[]
  if ('modalities.input' in changes || 'modalities.output' in changes) {
    metadata.modalities = {
      input: (changes['modalities.input'] as string[] | null) ?? [],
      output: (changes['modalities.output'] as string[] | null) ?? [],
    }
  }
  return { ...detail, metadata }
}

type Detail = ProviderModelDetail
type Fixture = {
  details: Record<string, Detail>
  reads: string[]
  writes: Record<string, unknown>[]
  selections: Record<string, unknown>[]
  read?: (route: Route, detail: Detail) => Promise<void>
  save?: (route: Route, detail: Detail, body: Record<string, unknown>) => Promise<void>
  selection?: (route: Route, detail: Detail, body: Record<string, unknown>) => Promise<void>
  failInventory: boolean
  inventoryReads: number
}

async function setup(page: Page, inventoryExtras: Record<string, unknown> = {}): Promise<Fixture> {
  await prepareApp(page)
  await page.setViewportSize({ width: 1920, height: 1080 })
  const provider = {
    id: providerId,
    name: 'Editing Provider',
    rpm_limit: 90,
    vendor: 'openai',
    protocol: 'openai-compatible',
    base_url: 'https://fixture.invalid/v1',
    use_proxy: false,
    channel: 'default',
    vendor_options: {},
    configured_credential_fields: ['api_key'],
    is_enabled: true,
    created_at: timestamp,
    updated_at: timestamp,
  }
  const fixture: Fixture = {
    details: { 'model-a': model('model-a', 'Alpha Model'), 'model-b': model('model-b', 'Beta Model') },
    reads: [],
    writes: [],
    selections: [],
    failInventory: false,
    inventoryReads: 0,
  }
  await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const path = url.pathname.replace('/api/v1', '')
    if (request.method() === 'GET' && path === '/providers') {
      await route.fulfill({ json: { data: routePage([provider]) } })
    } else if (request.method() === 'GET' && path === basePath) {
      await route.fulfill({ json: { data: provider } })
    } else if (request.method() === 'GET' && path === `${basePath}/models`) {
      fixture.inventoryReads += 1
      await route.fulfill(
        fixture.failInventory
          ? { status: 503, json: { error: 'Fixture inventory refresh unavailable' } }
          : {
              json: {
                data: {
                  ...inventoryExtras,
                  ...routePage(
                    Object.values(fixture.details).map((detail) => ({
                      ...detail,
                      name: detail.metadata.name,
                      specification: {
                        limit: detail.metadata.limit,
                        modalities: null,
                        reasoning_efforts: detail.metadata.reasoning_efforts,
                      },
                    })),
                  ),
                },
              },
            },
      )
    } else if (request.method() === 'GET' && path === `${basePath}/model`) {
      const id = url.searchParams.get('model_id')!
      fixture.reads.push(id)
      const detail = fixture.details[id]
      if (fixture.read) await fixture.read(route, detail)
      else await route.fulfill({ json: { data: detail } })
    } else if (request.method() === 'PATCH' && path === `${basePath}/model`) {
      const body = request.postDataJSON() as Record<string, unknown>
      fixture.writes.push(body)
      const detail =
        fixture.details[url.searchParams.get('model_id') ?? String(body.model_id)] ?? fixture.details['model-a']
      if (fixture.save) await fixture.save(route, detail, body)
      else await route.fulfill({ json: { data: detail } })
    } else if (request.method() === 'PATCH' && path === `${basePath}/model/selection`) {
      const body = request.postDataJSON() as Record<string, unknown>
      fixture.selections.push(body)
      const detail = fixture.details['model-a']
      if (fixture.selection) await fixture.selection(route, detail, body)
      else {
        detail.selection_policy = body.policy as Detail['selection_policy']
        detail.revision += 1
        await route.fulfill({ json: { data: detail } })
      }
    } else {
      await route.fallback()
    }
  })
  await page.goto(`${basePath}?view=models`)
  await expect(page.getByRole('heading', { name: provider.name })).toBeVisible()
  return fixture
}

async function openModel(page: Page, name: string) {
  await page.getByRole('row').filter({ hasText: name }).getByRole('cell').filter({ hasText: name }).click()
}

test('fingerprint filters share the inventory projection and keep compact rows', async ({ page }) => {
  await setup(page, {
    fingerprint_statuses: {
      'model-a': {
        state: 'mismatch',
        automatic_match_kind: 'exact',
        target_match_kind: 'exact',
        last_samples: [],
        last_scores: [],
      },
    },
    model_routing_holds: { 'model-b': { kind: 'temporary', reason: 'Test hold', retry_at_unix_ms: 1800000000000 } },
  })
  const alpha = page.getByRole('row').filter({ hasText: 'Alpha Model' })
  const beta = page.getByRole('row').filter({ hasText: 'Beta Model' })
  await expect(alpha).toContainText('Mismatch')
  await expect(beta).toContainText('Paused · Test hold · Retry at')
  await expect(alpha.getByRole('cell')).toHaveCount(9)
  const rowHeight = await alpha.evaluate((row: HTMLElement) => row.offsetHeight)
  expect(rowHeight).toBeLessThanOrEqual(65)
  expect(await beta.evaluate((row: HTMLElement) => row.offsetHeight)).toBe(rowHeight)
  await page.getByRole('button', { name: 'Filter models' }).click()
  await page.locator('#fp-filter').click()
  await page.getByRole('option', { name: 'Mismatch', exact: true }).click()
  await page.getByRole('button', { name: 'Show models' }).click()
  await expect(beta).toHaveCount(0)
  await expect(alpha).toBeVisible()
  await page.setViewportSize({ width: 390, height: 844 })
  await expect(page.locator('article').filter({ hasText: 'Alpha Model' })).toBeVisible()
  await expect(page.locator('article').filter({ hasText: 'Beta Model' })).toHaveCount(0)
})

test('fingerprint target edits, conflicts and probe state follow the selected model', async ({ page }) => {
  await setup(page)
  let revision = 1
  let top = 3
  let probing = false
  const active = { run_id: 'run', started_at_unix_ms: 1 }
  const bank = {
    available: true,
    read_only: false,
    models: [],
    bank_version: '2026-12-27T08:59:18.383Z',
    bank_sha256: '0123456789abcdef'.repeat(4),
  }
  await page.route('**/api/v1/fingerprints/bank', (route) => route.fulfill({ json: { data: bank } }))
  const bankResponse = page.waitForResponse('**/api/v1/fingerprints/bank')
  await page.route('**/fingerprints/detail?*', async (route) => {
    // 首次打开时参考库先返回，详情还未渲染参考库状态。
    await (await bankResponse).finished()
    await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => resolve())))
    const model_id = new URL(route.request().url()).searchParams.get('model_id')
    const target = `ref-${model_id}`
    return route.fulfill({
      json: {
        data: {
          model_id,
          revision,
          target_mode: 'auto',
          top_k: model_id === 'model-a' ? top : 1,
          min_confidence: 0.5,
          reasoning_effort: 'off',
          status: {
            state: probing ? 'checking' : 'untested',
            active_probe: probing ? active : null,
            automatic_target_id: target,
            automatic_match_kind: 'exact',
            resolved_target_id: target,
            target_match_kind: 'exact',
            last_scores: model_id === 'model-b' ? [{ model_id: target, probability: 0.9945, score: 0.9412 }] : [],
            last_samples: [],
          },
        },
      },
    })
  })
  await page.route('**/fingerprints/target', (route) => {
    const body = route.request().postDataJSON()
    expect(body.revision).toBe(revision)
    revision++
    if (revision === 2) return route.fulfill({ status: 409, json: { code: 'fingerprint_revision_conflict' } })
    top = body.top_k
    return route.fulfill({
      json: {
        data: {
          ...body,
          revision,
          status: {
            state: 'untested',
            automatic_target_id: 'ref-model-a',
            automatic_match_kind: 'exact',
            resolved_target_id: 'ref-model-a',
            target_match_kind: 'exact',
            last_scores: [],
            last_samples: [],
          },
        },
      },
    })
  })
  await page.route('**/fingerprints/actions/probe', (route) => {
    probing = true
    return route.fulfill({ status: 202, json: { data: { active_probe: active } } })
  })
  await openModel(page, 'Alpha Model')
  const save = page.getByRole('button', { name: 'Save', exact: true })
  await expect(page.locator('#fp-target')).toHaveValue('Auto · ref-model-a')
  await expect(page.getByTitle(`${bank.bank_version} 0123456789`, { exact: true })).toHaveText(
    /^Fingerprint bank · \d+\/\d+\/\d{4} \d{2}:\d{2}:\d{2}$/,
  )
  await expect(page.getByRole('button', { name: 'Update', exact: true })).toBeEnabled()
  await expect(page.getByRole('button', { name: 'Check now' })).toBeEnabled()
  await expect(save).toHaveCount(0)
  await page.getByRole('button', { name: 'Advanced', exact: true }).click()
  const input = page.locator('#fp-top')
  await input.fill('4')
  await save.click()
  await expect(page.getByText('Settings changed elsewhere. Refresh to reload.')).toBeVisible()
  await page.getByRole('alert').getByRole('button', { name: 'Refresh', exact: true }).click()
  await expect(input).toHaveValue('3')
  await input.fill('5')
  await save.click()
  await expect(save).toHaveCount(0)
  await expect(input).toHaveValue('5')
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await openModel(page, 'Beta Model')
  await expect(page.locator('#fp-target')).toHaveValue(/ref-model-b/)
  await page.getByRole('button', { name: 'Advanced', exact: true }).click()
  await expect(input).toHaveValue('1')
  await page.getByRole('button', { name: 'Check now' }).click()
  await expect(page.getByRole('status').filter({ hasText: 'Checking' })).toHaveText('Checking…')
  await expect(page.getByText('Previous', { exact: true })).toBeVisible()
  await expect(page.getByText('Closest', { exact: true })).toBeVisible()
  await expect(page.getByText('Probability', { exact: true })).toBeVisible()
  await expect(page.getByText('99.45%', { exact: true })).toBeVisible()
  probing = false
  await expect(page.getByRole('button', { name: 'Check now' })).toBeEnabled()
  await expect(page.getByText('Previous', { exact: true })).toHaveCount(0)
  await expect(page.locator('[data-extension-slot^="provider-model-"]')).toHaveCount(0)
})

test('max output can be set from the inventory, cleared and restored independently', async ({ page }) => {
  const fixture = await setup(page)
  await page.route('**/api/v1/settings/rpm_admission', (route) =>
    route.fulfill({ json: { data: settingResponse(route) } }),
  )
  fixture.save = async (route, detail, body) => {
    const saved = {
      ...applyChanges(detail, body.changes as Record<string, unknown>),
      revision: detail.revision + 1,
      pinned_fields: ['limit.output'],
      restorable_fields: ['limit.output'],
    }
    fixture.details[detail.id] = saved
    await route.fulfill({ json: { data: saved } })
  }
  const cell = page.getByRole('button', { name: 'Max output tokens model-a', exact: true })
  await cell.click()
  await page.getByRole('spinbutton', { name: 'Max output tokens' }).fill('96000')
  await page.getByRole('button', { name: 'Save', exact: true }).click()
  await expect.poll(() => fixture.writes.map((write) => write.changes)).toEqual([{ 'limit.output': 96000 }])
  await expect(cell).toContainText('96')
  await openModel(page, 'Alpha Model')
  const output = page.locator('#provider-model-limit-output')
  await expect(output).toHaveValue('96000')
  await output.fill('')
  await expect(page.locator('#provider-model-limit-context')).toHaveValue('128000')
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(() => fixture.writes[1]?.changes).toEqual({ 'limit.output': null })
  let restored: unknown
  await page.route('**/model/restore-sync', async (route) => {
    restored = route.request().postDataJSON().fields
    const detail = fixture.details['model-a']
    await route.fulfill({
      json: {
        data: {
          ...applyChanges(detail, { 'limit.output': 32000 }),
          revision: detail.revision + 1,
          pinned_fields: [],
          restorable_fields: [],
        },
      },
    })
  })
  await page.getByRole('button', { name: 'Restore sync Max output tokens' }).click()
  await expect(output).toHaveValue('32000')
  expect(restored).toEqual(['limit.output'])
})

for (const surface of ['detail', 'cell'] as const) {
  test(`${surface} submits only final operation requirements and explicitly cleared directions`, async ({ page }) => {
    const fixture = await setup(page)
    fixture.details['model-a'].metadata.modalities = {}
    if (surface === 'detail') await openModel(page, 'Alpha Model')
    else await page.getByRole('button', { name: 'Modalities model-a', exact: true }).click()

    const purposes = page.getByRole('combobox', { name: 'Model purposes', exact: true })
    await purposes.press('Enter')
    const inference = page.getByRole('option', { name: 'Inference', exact: true })
    await inference.click()
    await expect(inference).toHaveAttribute('aria-selected', 'true')
    await inference.click()
    await expect(inference).not.toHaveAttribute('aria-selected', 'true')
    await page.getByRole('option', { name: 'Image Generation', exact: true }).click()
    await page.keyboard.press('Escape')
    await expect(purposes).toBeFocused()
    await expect(purposes).toHaveText('Image Generation')
    await page.locator('[data-modality-select="input"]').click()
    const audio = page.getByRole('option', { name: 'Audio', exact: true })
    await audio.click()
    await audio.click()
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: surface === 'detail' ? 'Save model' : 'Save', exact: true }).click()
    await expect
      .poll(() => fixture.writes.map((write) => write.changes))
      .toEqual([{ operations: ['image_generation'], 'modalities.input': [], 'modalities.output': ['image'] }])
  })

  test(`${surface} modality editing keeps custom choices available and saves independent directions`, async ({
    page,
  }) => {
    const fixture = await setup(page)
    fixture.details['model-a'].metadata.modalities = { input: ['text', 'binary'], output: ['text'] }
    await page.route('**/api/v1/settings/rpm_admission', (route) =>
      route.fulfill({ json: { data: settingResponse(route) } }),
    )
    if (surface === 'detail') await openModel(page, 'Alpha Model')
    else await page.getByRole('button', { name: 'Modalities model-a', exact: true }).click()

    const input = page.locator('[data-modality-select="input"]')
    await input.click()
    const custom = page.getByRole('option', { name: 'binary', exact: true })
    await custom.click()
    await expect(custom).toBeVisible()
    await expect(custom).not.toHaveAttribute('aria-selected', 'true')
    await custom.click()
    await expect(custom).toHaveAttribute('aria-selected', 'true')
    await page.getByRole('option', { name: 'Audio', exact: true }).click()
    await page.keyboard.press('Escape')
    await page.locator('[data-modality-select="output"]').click()
    await page.getByRole('option', { name: 'Image', exact: true }).click()
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: surface === 'detail' ? 'Save model' : 'Save', exact: true }).click()
    await expect
      .poll(() => fixture.writes.map((write) => write.changes))
      .toEqual([{ 'modalities.input': ['text', 'audio', 'binary'], 'modalities.output': ['text', 'image'] }])
  })
}

const peakTimezone = (page: Page) => page.locator('[data-price-editor] button[id$="-peak-timezone"]')

test('new peak pricing defaults to the browser timezone and accepts only listed options', async ({ page }) => {
  const fixture = await setup(page)
  fixture.details['model-a'].metadata.cost = { input: '1' }
  await openModel(page, 'Alpha Model')
  await page.getByRole('button', { name: 'Add peak pricing' }).click()
  const timezone = peakTimezone(page)
  const browserZone = await page.evaluate(() => Intl.DateTimeFormat().resolvedOptions().timeZone)
  await expect(timezone).toHaveText(browserZone)
  await timezone.click()
  const search = page.getByPlaceholder('Search timezones')
  await expect(search).toBeFocused()
  await search.fill('asia')
  const shanghai = page.getByRole('option', { name: /Asia\/Shanghai/ })
  await expect(shanghai).toBeVisible()
  await expect(page.getByRole('option', { name: /Europe\/London/ })).toHaveCount(0)
  await expect(page.getByRole('option', { name: 'asia', exact: true })).toHaveCount(0)
  await search.press('Escape')
  await expect(search).toBeHidden()
  await expect(timezone).toHaveText(browserZone)
  await timezone.click()
  await search.fill('UTC+8')
  await expect(shanghai).toBeVisible()
  await expect(page.getByRole('option', { name: /UTC\+08:45/ })).toHaveCount(0)
  await shanghai.click()
  await expect(timezone).toHaveText('Asia/Shanghai')
})

test('opening peak pricing stays clean and saving a multiplier preserves the timezone alias', async ({ page }) => {
  const fixture = await setup(page)
  fixture.details['model-a'].metadata.cost = {
    input: '1',
    peak: { timezone: 'Asia/Calcutta', weekdays: [1], ranges: [{ start: '09:00', end: '10:00' }], multiplier: '1' },
  }
  await openModel(page, 'Alpha Model')
  await expect(peakTimezone(page)).toHaveText('Asia/Calcutta')
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(nameField(page)).toBeHidden()
  await expect(discardDialog(page)).toHaveCount(0)
  await openModel(page, 'Alpha Model')
  await page.locator('input[id$="-peak-multiplier"]').fill('2')
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect
    .poll(() => fixture.writes)
    .toMatchObject([{ changes: { 'cost.peak': { timezone: 'Asia/Calcutta', multiplier: '2' } } }])
})

test('peak times use the configured timezone and preserve midnight as the end of day', async ({ page }) => {
  const fixture = await setup(page)
  fixture.details['model-a'].metadata.cost = {
    input: '1',
    peak: { timezone: 'Asia/Calcutta', weekdays: [1], ranges: [{ start: '09:00', end: '24:00' }], multiplier: '1' },
  }
  await openModel(page, 'Alpha Model')
  const editor = page.locator('[data-peak-pricing-editor]')
  const times = editor.getByRole('button', { name: 'Choose time' })
  await expect(times).toHaveCount(2)
  await expect(editor.locator('input[id$="-range-0-end"]:valid')).toHaveValue('00:00')
  await editor.getByRole('button', { name: 'Add time range' }).click()
  await expect(times).toHaveCount(4)
  await editor.getByRole('button', { name: 'Remove range 2' }).click()
  await expect(times).toHaveCount(2)
  await times.first().click()
  const picker = page.locator('[data-date-time-picker=time]')
  await picker.getByRole('spinbutton', { name: 'Minute' }).fill('45')
  await picker.getByRole('button', { name: 'Confirm' }).click()
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect
    .poll(() => fixture.writes)
    .toMatchObject([
      { changes: { 'cost.peak': { timezone: 'Asia/Calcutta', ranges: [{ start: '09:45', end: '24:00' }] } } },
    ])
})

test('rejected peak pricing retains the model draft and clears the error when discarded', async ({ page }) => {
  const fixture = await setup(page)
  await page.route('**/api/v1/settings/rpm_admission', (route) =>
    route.fulfill({ json: { data: settingResponse(route) } }),
  )
  fixture.details['model-a'].metadata.cost = {
    input: '1',
    peak: { timezone: 'UTC', weekdays: [1], ranges: [{ start: '09:00', end: '10:00' }], multiplier: '1' },
  }
  fixture.save = async (route) => {
    await route.fulfill({
      status: 400,
      json: {
        error: 'Invalid Provider Model changes',
        code: 'PROVIDER_MODEL_INVALID_CHANGES',
        params: { error: 'Unknown peak pricing timezone' },
      },
    })
  }
  await openModel(page, 'Alpha Model')
  await nameField(page).fill('Retained pricing draft')
  const timezone = peakTimezone(page)
  await timezone.click()
  await page.getByPlaceholder('Search timezones').fill('New York')
  await page.getByRole('option', { name: /America\/New_York/ }).click()
  await page.getByRole('button', { name: 'Save model', exact: true }).click()

  const alert = page.getByRole('alert').filter({ hasText: 'Cannot save' })
  await expect(alert).toContainText('Unknown peak pricing timezone')
  await expect(nameField(page)).toHaveValue('Retained pricing draft')
  await expect(timezone).toHaveText('America/New_York')
  expect(fixture.writes[0].changes).toMatchObject({ 'cost.peak': { timezone: 'America/New_York' } })
  await expect(page.getByRole('button', { name: 'Save model', exact: true })).toBeEnabled()
  expect(fixture.writes).toHaveLength(1)

  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await discardDialog(page).getByRole('button', { name: 'Discard changes', exact: true }).click()
  await openModel(page, 'Beta Model')
  await expect(nameField(page)).toHaveValue('Beta Model')
  await expect(alert).toHaveCount(0)
})

test('unregistered reasoning efforts can be selected, saved, and reopened from the model cell', async ({ page }) => {
  const fixture = await setup(page)
  fixture.details['model-a'].metadata.reasoning_efforts = null
  fixture.save = async (route, detail, body) => {
    const saved = { ...applyChanges(detail, body.changes as Record<string, unknown>), revision: detail.revision + 1 }
    fixture.details[detail.id] = saved
    await route.fulfill({ json: { data: saved } })
  }

  const cell = page.getByRole('button', { name: 'Reasoning effort model-a', exact: true })
  await expect(cell).toHaveText('Not registered')
  await cell.click()
  const picker = page.getByRole('combobox', { name: 'Reasoning effort', exact: true })
  await expect(picker).toHaveText('Select supported reasoning efforts')
  await picker.click()
  const high = page.getByRole('option', { name: 'high', exact: true })
  await expect(high).toHaveAttribute('aria-checked', 'false')
  await high.click()
  await page.getByRole('combobox', { name: 'Search or enter a custom effort', exact: true }).fill('adaptive')
  await page.getByRole('option', { name: 'Add "adaptive"', exact: true }).click()
  await page.keyboard.press('Escape')
  const editor = page.getByRole('dialog')
  await editor.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(editor).toBeHidden()

  await expect(cell).toHaveText('high, adaptive')
  expect(fixture.writes.map((write) => write.changes)).toEqual([{ reasoning_efforts: ['high', 'adaptive'] }])
  await cell.click()
  await picker.click()
  await expect(high).toHaveAttribute('aria-checked', 'true')
  await expect(page.getByRole('option', { name: 'adaptive', exact: true })).toHaveAttribute('aria-checked', 'true')
})

test('cell editors keep optional explanations behind help hints', async ({ page }) => {
  await setup(page)
  await page.getByRole('button', { name: 'Reasoning effort model-a', exact: true }).click()
  const popover = page.getByRole('dialog')
  await expect(popover.getByLabel('Reasoning effort', { exact: true })).toBeVisible()
  await expect(popover.getByText('Record the reasoning efforts this model accepts')).toBeHidden()
  await popover.locator('[data-slot="field-hint"]').hover()
  await expect(page.locator('[data-slot="tooltip-content"]').first()).toContainText(
    'Record the reasoning efforts this model accepts',
  )
  await page.keyboard.press('Escape')
  await page.keyboard.press('Escape')

  await page.getByRole('button', { name: 'Availability when adding models model-a', exact: true }).click()
  await expect(page.getByRole('dialog').getByText('Controls whether this upstream model can be chosen')).toBeHidden()
  await page.getByRole('dialog').locator('[data-slot="field-hint"]').hover()
  await expect(page.locator('[data-slot="tooltip-content"]').first()).toContainText(
    'Controls whether this upstream model can be chosen',
  )
  await expect(page.locator('[data-slot="tooltip-content"]').first()).not.toContainText('immediately')
})

const discardDialog = (page: Page) => page.getByRole('alertdialog', { name: 'Discard unsaved model changes?' })
const nameField = (page: Page) => page.locator('#provider-model-name')

test('detail footer saves an RPM-only change once without rewriting the model specification', async ({ page }) => {
  const fixture = await setup(page)
  const rpmWrites: unknown[] = []
  const worker = { provider_id: '', worker_id: providerId, worker_engine_id: 'one', model: 'model-a', rpm_limit: 30 }
  const workers = [worker, { ...worker, worker_engine_id: 'two', rpm_limit: 40 }]
  await page.route('**/api/v1/settings/rpm_admission', async (route) => {
    if (route.request().method() === 'PUT') {
      rpmWrites.push(route.request().postDataJSON().setting.value)
      await route.fulfill({ json: { data: settingResponse(route) } })
    } else {
      const stored = { preferred_wait_ms: 0, total_wait_ms: 0, queue_capacity: 1, destinations: workers }
      await route.fulfill({ json: { data: settingResponse(route, stored) } })
    }
  })
  await page.reload()
  await expect(page.getByText('Total limit 90 RPM')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Request limit for model-a: No separate limit' })).toBeVisible()
  await openModel(page, 'Alpha Model')
  const rpm = page.getByRole('spinbutton', { name: 'Model limit', exact: true })
  await expect(rpm).toHaveAttribute('placeholder', 'No separate limit')
  await rpm.fill('12')
  await page.getByRole('button', { name: 'Save model', exact: true }).click()
  await expect.poll(() => rpmWrites.length).toBe(1)
  expect(rpmWrites[0]).toMatchObject({
    destinations: [...workers, { provider_id: providerId, model: 'model-a', rpm_limit: 12 }],
  })
  expect(fixture.writes).toEqual([])
})

test('RPM failure after a successful specification save protects the remaining draft and retries only RPM', async ({
  page,
}) => {
  const fixture = await setup(page)
  const gate = deferred()
  let writes = 0
  await page.route('**/api/v1/settings/rpm_admission', async (route) => {
    if (route.request().method() === 'PUT' && ++writes === 1) {
      await gate.promise
      await route.fulfill({ status: 400, json: { error: 'RPM unavailable' } })
    } else await route.fulfill({ json: { data: settingResponse(route) } })
  })
  fixture.save = async (route, detail, body) => {
    const saved = applyChanges(detail, body.changes as Record<string, unknown>)
    await route.fulfill({ json: { data: { ...saved, revision: 2 } } })
  }
  await openModel(page, 'Alpha Model')
  const limit = page.getByRole('spinbutton', { name: 'Model limit', exact: true })
  const save = page.getByRole('button', { name: 'Save model', exact: true })
  await nameField(page).fill('Saved specification')
  await limit.fill('75')
  await save.click()
  await expect.poll(() => writes).toBe(1)
  await expect(page.getByText('Model details saved', { exact: false }).first()).toBeVisible()
  await expect(nameField(page)).toBeDisabled()
  await page.evaluate(() => history.back())
  await expect(page).toHaveURL(/model=model-a/)
  gate.resolve()
  await expect(limit).toHaveAttribute('aria-invalid', 'true')
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(limit).toHaveValue('75')
  await save.click()
  await expect(page.getByText('RPM settings saved')).toBeVisible()
  expect(writes).toBe(2)
  expect(fixture.writes).toHaveLength(1)
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(page).toHaveURL(`/admin${basePath}?view=models`)
})

test('late Alpha detail cannot replace Beta after an in-app model switch', async ({ page }) => {
  const fixture = await setup(page)
  const gate = deferred()
  fixture.read = async (route, detail) => {
    if (detail.id === 'model-a') await gate.promise
    await route.fulfill({ json: { data: detail } })
  }
  await openModel(page, 'Alpha Model')
  await expect.poll(() => fixture.reads).toEqual(['model-a'])
  const cancelled = page.waitForEvent(
    'requestfailed',
    (request) => new URL(request.url()).searchParams.get('model_id') === 'model-a',
  )
  await page.evaluate(() => history.back())
  await expect(page).toHaveURL(`/admin${basePath}?view=models`)
  await openModel(page, 'Beta Model')
  await expect(nameField(page)).toHaveValue('Beta Model')
  gate.resolve()
  await cancelled
  await expect(nameField(page)).toHaveValue('Beta Model')
  await expect(page).toHaveURL(/model=model-b/)
  await expect(nameField(page)).toBeEnabled()
})

test('dirty Back, Forward and internal navigation preserve or discard the draft as confirmed', async ({ page }) => {
  await setup(page)
  await openModel(page, 'Alpha Model')
  await nameField(page).fill('Unsaved Alpha')
  await page.evaluate(() => history.back())
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(nameField(page)).toHaveValue('Unsaved Alpha')
  await expect(page).toHaveURL(/model=model-a/)
  await page.evaluate(() => history.back())
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(`/admin${basePath}?view=models`)
  await page.evaluate(() => history.forward())
  await expect(nameField(page)).toHaveValue('Alpha Model')
  await nameField(page).fill('Unsaved Alpha')
  await page
    .getByRole('navigation', { name: 'Provider details' })
    .getByRole('link', { name: 'Connection settings' })
    .click()
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(nameField(page)).toHaveValue('Unsaved Alpha')
  await page
    .getByRole('navigation', { name: 'Provider details' })
    .getByRole('link', { name: 'Connection settings' })
    .click()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/view=connection/)
  await expect(nameField(page)).toHaveCount(0)
  await page.evaluate(() => history.back())
  await expect(nameField(page)).toHaveValue('Alpha Model')
  await nameField(page).fill('Unsaved forward draft')
  await page.evaluate(() => history.forward())
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(nameField(page)).toHaveValue('Unsaved forward draft')
  await expect(page).toHaveURL(/model=model-a/)
  await page.evaluate(() => history.forward())
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await expect(page).toHaveURL(/view=connection/)
})

async function chooseManualTemplate(page: Page) {
  await page.getByRole('button', { name: 'Add manually', exact: true }).click()
  await page.locator('#manual-provider-model-search').fill('openai/gpt-5.4')
  await page.getByRole('option', { name: /GPT-5\.4.*openai\/gpt-5\.4/ }).click()
  await page.getByRole('button', { name: 'Continue' }).click()
}

test('a missing model after an uncertain creation keeps the draft editable without automatic replay', async ({
  page,
}) => {
  await setup(page)
  let attempts = 0
  await page.route(`**/api/v1/providers/${providerId}/model/prepare`, (route) =>
    route.fulfill({ json: { data: model('gpt-5.4', 'Manual Model') } }),
  )
  await page.route(`**/api/v1/providers/${providerId}/models`, (route) => {
    if (route.request().method() !== 'POST') return route.fallback()
    attempts++
    return route.abort('failed')
  })
  await page.route(`**/api/v1/providers/${providerId}/model?model_id=gpt-5.4`, (route) =>
    route.fulfill({
      status: 404,
      json: { code: 'PROVIDER_MODEL_NOT_FOUND', message: 'Not found', commit_state: 'none', retryable: false },
    }),
  )
  await chooseManualTemplate(page)
  await nameField(page).fill('My manual draft')
  const save = page.getByRole('button', { name: 'Add model', exact: true })
  await save.click()
  await expect(
    page.getByText('The model was not created. Your draft is intact. You can submit it again.'),
  ).toBeVisible()
  await expect(nameField(page)).toHaveValue('My manual draft')
  await expect(save).toBeEnabled()
  expect(attempts).toBe(1)
})

test('mobile manual drawer retains dirty fields on Keep and closes only after confirmed discard', async ({ page }) => {
  await setup(page)
  await page.route(`**/api/v1/providers/${providerId}/model/prepare`, (route) =>
    route.fulfill({ json: { data: model('gpt-5.4', 'Manual Model') } }),
  )
  await chooseManualTemplate(page)
  await expect(nameField(page)).toHaveValue('Manual Model')
  await page.setViewportSize({ width: 390, height: 844 })
  await nameField(page).fill('Unsaved manual draft')
  await page.getByRole('button', { name: 'Close model editor' }).click()
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(nameField(page)).toHaveValue('Unsaved manual draft')
  await page.keyboard.press('Escape')
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Discard changes' }).click()
  await expect(nameField(page)).toHaveCount(0)
  await expect(page).not.toHaveURL(/model=/)
})

test('cancelling manual preparation prevents late results from reopening the editor', async ({ page }) => {
  await setup(page)
  const gate = deferred()
  let preparing = false
  await page.route(`**/api/v1/providers/${providerId}/model/prepare`, async (route) => {
    preparing = true
    await gate.promise
    await route.fulfill({ json: { data: model('gpt-5.4', 'Manual Model') } })
  })
  await chooseManualTemplate(page)
  await expect.poll(() => preparing).toBe(true)
  const cancelled = page.waitForEvent('requestfailed', (request) => request.url().endsWith('/model/prepare'))
  await page.getByRole('dialog', { name: 'Add a model manually' }).getByRole('button', { name: 'Cancel' }).click()
  gate.resolve()
  await cancelled
  await expect(nameField(page)).toHaveCount(0)
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(page).not.toHaveURL(/model=/)
})

test('pending save locks fields, availability, Cancel, repeated save, and browser navigation', async ({ page }) => {
  const fixture = await setup(page)
  const gate = deferred()
  fixture.save = async (route, detail, body) => {
    await gate.promise
    const saved = applyChanges(detail, body.changes as Record<string, unknown>)
    await route.fulfill({ json: { data: { ...saved, revision: 2 } } })
  }
  await openModel(page, 'Alpha Model')
  await nameField(page).fill('Saved Alpha')
  await page.getByRole('button', { name: 'Save model' }).click()
  await expect.poll(() => fixture.writes.length).toBe(1)
  await expect(nameField(page)).toBeDisabled()
  await expect(page.getByLabel('Availability when adding models')).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Save model' })).toBeDisabled()
  await page.evaluate(() => history.back())
  await expect(page).toHaveURL(/model=model-a/)
  await expect(discardDialog(page)).toHaveCount(0)
  gate.resolve()
  await expect(nameField(page)).toBeEnabled()
  await expect(nameField(page)).toHaveValue('Saved Alpha')
  expect(fixture.writes).toHaveLength(1)
})

test('availability writes preserve unsaved specifications and advance the next save revision', async ({ page }) => {
  const fixture = await setup(page)
  await openModel(page, 'Alpha Model')
  await nameField(page).fill('Unsaved specification')
  await page.getByLabel('Availability when adding models').click()
  await page.getByRole('option', { name: "Don't allow" }).click()
  await expect.poll(() => fixture.selections.length).toBe(1)
  await expect(page.getByLabel('Availability when adding models')).toBeEnabled()
  await expect(nameField(page)).toHaveValue('Unsaved specification')
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(discardDialog(page)).toBeVisible()
  await page.getByRole('button', { name: 'Keep editing' }).click()
  fixture.save = async (route, detail, body) => {
    const saved = applyChanges(detail, body.changes as Record<string, unknown>)
    await route.fulfill({ json: { data: { ...saved, revision: 3 } } })
  }
  await page.getByRole('button', { name: 'Save model' }).click()
  await expect.poll(() => fixture.writes.length).toBe(1)
  expect(fixture.writes[0]).toMatchObject({ revision: 2, changes: { name: 'Unsaved specification' } })
  await expect(nameField(page)).toBeEnabled()
})

test('saved revision survives refresh failure and Retry refreshes without repeating the write', async ({ page }) => {
  const fixture = await setup(page)
  fixture.save = async (route, detail, body) => {
    const saved = { ...applyChanges(detail, body.changes as Record<string, unknown>), revision: 7 }
    fixture.details[detail.id] = saved
    fixture.failInventory = true
    await route.fulfill({ json: { data: saved } })
  }
  await openModel(page, 'Alpha Model')
  await nameField(page).fill('Authoritative saved name')
  await page.getByRole('button', { name: 'Save model' }).click()
  const warning = page.getByText('Model changes were saved, but related data could not be refreshed.')
  await expect(warning).toBeVisible()
  await expect(nameField(page)).toHaveValue('Authoritative saved name')
  const readsBeforeRetry = fixture.inventoryReads
  fixture.failInventory = false
  await page.getByRole('alert').filter({ has: warning }).getByRole('button', { name: 'Retry', exact: true }).click()
  await expect(warning).toHaveCount(0)
  await expect.poll(() => fixture.inventoryReads).toBeGreaterThan(readsBeforeRetry)
  expect(fixture.writes).toHaveLength(1)
  await nameField(page).fill('Next revision')
  fixture.save = async (route, detail, body) => {
    const saved = applyChanges(detail, body.changes as Record<string, unknown>)
    await route.fulfill({ json: { data: { ...saved, revision: 8 } } })
  }
  await page.getByRole('button', { name: 'Save model' }).click()
  await expect.poll(() => fixture.writes.length).toBe(2)
  expect(fixture.writes[1]).toMatchObject({ revision: 7, changes: { name: 'Next revision' } })
  await expect(nameField(page)).toBeEnabled()
})
