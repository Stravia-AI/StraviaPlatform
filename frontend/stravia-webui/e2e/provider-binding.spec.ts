import { expect, type Page } from '@playwright/test'
import type { Provider, ProviderModelDetail, ProviderModelSummary, Route } from '../src/lib/types'
import { api, test } from './management-fixture'

async function listRoutes(page: Page) {
  const { items, total } = await api<{ items: Route[]; total: number }>(page, '/models')
  expect(total).toBe(items.length)
  return items
}

async function account(page: Page, origin: string, name: string, ids: string[], protocol = 'openai-compatible') {
  const provider = await api<Provider>(page, '/providers', 'POST', {
    name,
    source: { type: 'custom', vendor: 'custom', channel: 'default', protocol, base_url: `${origin}/local-upstream/v1` },
    credential: { type: 'none' },
  })
  for (const id of ids) {
    await api(page, `/providers/${provider.id}/models`, 'POST', {
      model_id: id,
      metadata: {
        id,
        name: id,
        modalities: { input: ['text', 'image'], output: ['text'] },
        reasoning_efforts: ['low', 'medium', 'high'],
      },
      template_id: null,
    })
  }
  return provider
}

test('declaring a purpose preserves one-sided metadata and binds the saved operation', async ({ page, management }) => {
  const provider = await account(page, management.origin, 'Declaration pool', [])
  const base = `/providers/${provider.id}`
  const id = 'unset'
  const metadata = { schema_version: 2, operations: [], features: ['vision'], modalities: { input: ['image'] } }
  await api(page, `${base}/models`, 'POST', { model_id: id, metadata: { id, ...metadata } })
  const { items } = await api<{ items: ProviderModelSummary[] }>(page, `${base}/models`)
  expect(items[0].specification).toMatchObject(metadata)
  expect(items[0].specification.modalities).toEqual({ input: ['image'] })
  expect(items[0].route_purposes).toEqual([])
  await page.goto(`${management.origin}/admin${base}?view=models`)
  const trigger = page.getByRole('button', { name: `Bind ${id} to a model` })
  await expect(trigger).toHaveText('Set purpose')
  await trigger.click()
  const dialog = page.getByRole('dialog', { name: 'Set purposes and bind' })
  await dialog.getByRole('checkbox', { name: 'Inference' }).click()
  await dialog.getByRole('button', { name: 'Save and bind' }).click()
  await expect(dialog).toBeHidden()
  const detail = await api<ProviderModelDetail>(page, `${base}/model?model_id=${id}`)
  expect(detail.metadata).toMatchObject({
    schema_version: 2,
    operations: ['infer'],
    features: ['vision'],
    modalities: { input: ['image'], output: ['text'] },
  })
  expect(detail.metadata).not.toHaveProperty('capabilities')
  expect(detail.route_purposes).toEqual(['inference'])
  expect(await listRoutes(page)).toMatchObject([{ model_id: id, purpose: 'inference' }])
})

test('batch binding rejects a stale item without saving any route and retries the corrected selection', async ({
  page,
  management,
}) => {
  const provider = await account(page, management.origin, 'Atomic pool', ['alpha', 'bravo', 'charlie'])
  await page.goto(`${management.origin}/admin/providers/${provider.id}?view=models`)
  await page.getByRole('button', { name: 'Batch bind', exact: true }).click()
  const dialog = page.getByRole('dialog', { name: 'Batch bind' })
  await dialog.getByRole('button', { name: 'Select all' }).click()
  await dialog.getByRole('checkbox', { name: /alpha/ }).click()
  const base = `/providers/${provider.id}/model`
  const { revision } = await api<{ revision: number }>(page, `${base}?model_id=charlie`)
  await api(page, `${base}/selection`, 'PATCH', { model_id: 'charlie', policy: 'force_disabled', revision })
  const attempts: string[][] = []
  page.on('request', (request) => {
    if (request.method() === 'POST' && request.url().endsWith('/api/v1/models/actions/bind-batch')) {
      attempts.push(request.postDataJSON().items.map((item: { model: string }) => item.model))
    }
  })
  await dialog.getByRole('button', { name: 'Bind (2)' }).click()
  await expect(dialog).toContainText('No bindings were saved')
  await expect(dialog.getByRole('checkbox', { checked: true })).toHaveCount(2)
  const rejected = dialog.locator('[data-error="true"]')
  await expect(rejected).toContainText('unavailable for new bindings')
  await expect(rejected.getByRole('checkbox')).toHaveAccessibleName(/charlie/)
  expect(await listRoutes(page)).toEqual([])
  await rejected.getByRole('checkbox').click()
  await dialog.getByRole('button', { name: 'Retry (1)' }).click()
  await expect(dialog).toBeHidden()
  expect((await listRoutes(page)).map((route) => route.model_id)).toEqual(['bravo'])
  expect(attempts).toEqual([['bravo', 'charlie'], ['bravo']])
})

test('batch binding joins the selected lane, creates new models and deletes only orphaned models', async ({
  page,
  management,
}) => {
  await page.setViewportSize({ width: 1280, height: 720 })
  const first = await account(page, management.origin, 'First pool', ['shared', 'standalone'])
  const openBatch = async (id: string) => {
    await page.goto(`${management.origin}/admin/providers/${id}?view=models`)
    await expect(page.getByRole('link', { name: 'New model from this provider' })).toHaveCount(0)
    const trigger = page.getByRole('button', { name: 'Batch bind', exact: true })
    await expect(trigger).toBeEnabled()
    await trigger.click()
  }
  const dialog = page.getByRole('dialog', { name: 'Batch bind' })
  await openBatch(first.id)
  const choices = dialog.getByRole('checkbox')
  const routes = () => listRoutes(page)
  await expect(choices).toHaveCount(2)
  await dialog.getByRole('button', { name: 'Select all' }).click()
  await expect(choices.first()).toBeChecked()
  await expect(choices.last()).toBeChecked()
  await dialog.getByRole('button', { name: 'Bind (2)' }).click()
  await expect(dialog).toBeHidden()
  const initial = await routes()
  expect(initial.map((item) => item.model_id).sort()).toEqual(['shared', 'standalone'])
  const second = await account(page, management.origin, 'Second pool', ['shared'])
  const profile = {
    priority: -8,
    config_mode: 'shared',
    first_token_timeout_ms: 42000,
    target_retry_budget: 3,
    target_cooldown_ms: 9000,
    thinking_level_map: ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'].map((level) => ({
      level,
      control: { type: 'hidden' },
      source: 'overridden',
    })),
  }
  await api(page, '/models/shared', 'PATCH', {
    targets: [
      { backend_kind: 'provider', provider_id: first.id, model: 'shared', priority: 0 },
      { backend_kind: 'provider', provider_id: second.id, model: 'shared', ...profile },
    ],
  })
  const current = await account(page, management.origin, 'New pool', ['shared', 'new-a', 'new-b'])
  await openBatch(current.id)
  await expect(choices).toHaveCount(3)
  await dialog.getByRole('button', { name: 'Same-provider only' }).click()
  await expect(dialog.getByRole('checkbox', { checked: true })).toHaveAccessibleName(/shared/)
  await dialog.getByRole('button', { name: /Invert/ }).click()
  await expect(dialog.getByRole('checkbox', { checked: true })).toHaveCount(2)
  await dialog.getByRole('checkbox', { checked: false }).click()
  await expect(dialog.getByRole('checkbox', { checked: true })).toHaveCount(3)
  const trigger = dialog.locator('[data-slot="batch-bind-layer-trigger"]')
  await expect(trigger).toHaveAttribute('aria-haspopup', 'dialog')
  await trigger.click()
  const popup = page.getByRole('dialog', { name: 'Choose layer for shared to shared' })
  const preview = page.locator('[data-slot="batch-bind-layer-preview"]')
  const layers = page.getByRole('listbox', { name: 'Available layers' })
  await expect(preview).toContainText('First pool')
  await layers.getByRole('option', { name: /Layer 2/ }).hover()
  await expect(preview).toContainText('Second pool')
  await expect(preview).toContainText('New pool')
  const layer1 = layers.getByRole('option', { name: /Layer 1/ })
  const layer2 = layers.getByRole('option', { name: /Layer 2/ })
  await expect(layer2).toBeFocused()
  await expect(layer2).toHaveAttribute('tabindex', '0')
  await expect(layer1).toHaveAttribute('tabindex', '-1')
  await expect(layer2).toContainText('1 target')
  await page.screenshot({ path: test.info().outputPath('batch-bind-preview.png'), animations: 'disabled' })
  const bounds = (await layers.boundingBox())!
  expect((await preview.boundingBox())!.x).toBeGreaterThanOrEqual(bounds.x + bounds.width - 1)
  const frame = (await dialog.boundingBox())!
  const pop = (await popup.boundingBox())!
  expect(pop.x).toBeGreaterThanOrEqual(frame.x - 1)
  expect(pop.x + pop.width).toBeLessThanOrEqual(frame.x + frame.width + 1)
  expect(pop.y).toBeGreaterThanOrEqual(0)
  expect(pop.y + pop.height).toBeLessThanOrEqual((await dialog.locator('[data-slot="dialog-footer"]').boundingBox())!.y)
  await page.keyboard.press('ArrowUp')
  await expect(layer1).toBeFocused()
  await expect(preview).toContainText('First pool')
  await page.keyboard.press('End')
  await expect(layer2).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(popup).toBeHidden()
  await expect(trigger).toHaveText('Layer 1')
  await trigger.press('Enter')
  await expect(layer1).toBeFocused()
  await page.keyboard.press('ArrowDown')
  await expect(layer2).toBeFocused()
  await expect(preview).toContainText('Second pool')
  await page.keyboard.press('Enter')
  await expect(trigger).toHaveText('Layer 2')
  await dialog.getByRole('button', { name: 'Bind (3)' }).click()
  await expect(dialog).toBeHidden()
  const bound = await routes()
  const shared = bound.find((route) => route.model_id === 'shared')!
  for (const id of [second.id, current.id]) {
    expect(shared.targets.find((t) => t.backend_kind === 'provider' && t.provider_id === id)).toMatchObject(profile)
  }
  expect(bound.map((item) => item.model_id).sort()).toEqual(['new-a', 'new-b', 'shared', 'standalone'])
  await api(page, '/models/actions/bind', 'POST', {
    backend_kind: 'provider',
    provider_id: current.id,
    model: 'new-b',
    route_id: 'new-a',
    priority: 5,
  })
  await page.goto(`${management.origin}/admin/providers`)
  await page.getByRole('button', { name: 'More actions for New pool' }).click()
  await page.getByRole('menuitem', { name: 'Delete provider…' }).click()
  const impact = page.getByRole('alertdialog')
  const orphan = impact.getByRole('listitem').filter({ hasText: 'new-a' })
  await expect(orphan).toContainText('new-b')
  await expect(orphan).toContainText('Delete model')
  await expect(impact.getByRole('listitem').filter({ hasText: 'shared' })).toContainText('Keep model')
  await expect(page.getByRole('menu')).toHaveCount(0)
  await page.screenshot({ path: test.info().outputPath('delete-provider-impact.png'), animations: 'disabled' })
  await impact.getByRole('button', { name: 'Delete provider' }).click()
  await expect(impact).toBeHidden()
  const remaining = await routes()
  expect(remaining.map((route) => route.model_id).sort()).toEqual(['shared', 'standalone'])
  expect(
    remaining
      .find((route) => route.model_id === 'shared')!
      .targets.map((t) => t.id)
      .sort(),
  ).toEqual(
    shared.targets
      .filter((t) => t.backend_kind === 'provider' && t.provider_id !== current.id)
      .map((t) => t.id)
      .sort(),
  )
  expect((await api<{ items: Provider[] }>(page, '/providers')).items.map((p) => p.id)).not.toContain(current.id)
})

test('provider deletion protects a platform binding when the only fallback is disabled', async ({
  page,
  management,
}) => {
  const primary = await account(page, management.origin, 'Vision pool', ['vision'])
  const fallback = await account(page, management.origin, 'Standby pool', ['backup'])
  const route = await api<Route>(page, '/models', 'POST', {
    purpose: 'inference',
    model_id: 'vision-route',
    targets: [
      { backend_kind: 'provider', provider_id: primary.id, model: 'vision' },
      { backend_kind: 'provider', provider_id: fallback.id, model: 'backup', enabled: false },
    ],
  })
  const path = '/media-understanding/image'
  const initialUnderstanding = await api<{ image: { revision: number } }>(page, '/media-understanding')
  await api(page, path, 'PUT', {
    revision: initialUnderstanding.image.revision,
    enabled: true,
    model_id: route.id,
    thinking_level: 'medium',
  })
  await page.goto(`${management.origin}/admin/providers`)
  const confirm = async () => {
    await page.getByRole('button', { name: 'More actions for Vision pool' }).click()
    await page.getByRole('menuitem', { name: 'Delete provider…' }).click()
    const impact = page.getByRole('alertdialog', { name: 'Delete Vision pool?' })
    await expect(impact).toContainText('Destinations to delete: 2')
    await expect(impact.getByRole('listitem')).toContainText('Delete model')
    await expect(impact.getByRole('listitem')).toContainText('Standby pool · backup · Disabled')
    await impact.getByRole('button', { name: 'Delete provider' }).click()
  }
  await confirm()
  const blocked = page.getByRole('alertdialog', { name: /Cannot delete.*Vision pool/ })
  await expect(blocked).toContainText('Media Understanding (Image)')
  await expect(blocked.getByRole('link')).toHaveAttribute('href', /media-understanding$/)
  expect((await api<Route>(page, '/models/vision-route')).targets).toEqual(route.targets)
  const activeUnderstanding = await api<{ image: { revision: number; enabled: boolean; model_id: string | null } }>(
    page,
    '/media-understanding',
  )
  expect(activeUnderstanding).toMatchObject({ image: { enabled: true, model_id: route.id } })
  await page.screenshot({ path: test.info().outputPath('provider-delete-conflict.png'), animations: 'disabled' })
  await blocked.getByRole('button', { name: 'Close' }).click()
  await api(page, path, 'PUT', {
    revision: activeUnderstanding.image.revision,
    enabled: false,
    model_id: null,
    thinking_level: null,
  })
  await confirm()
  await expect(page.getByRole('alertdialog')).toHaveCount(0)
  expect(await listRoutes(page)).toEqual([])
  expect((await api<{ items: Provider[] }>(page, '/providers')).items.map(({ id }) => id)).toEqual([fallback.id])
})

for (const hasTouch of [false, true]) {
  test.describe(hasTouch ? 'touch default' : 'desktop default', () => {
    test.use({ hasTouch, viewport: hasTouch ? { width: 390, height: 844 } : { width: 1280, height: 720 } })
    test('batch binding previews and submits the exact peer lane without manual selection', async ({
      page,
      management,
    }) => {
      const otherModels = ['shared', 'two', 'three', 'four', 'five', 'six', 'seven', 'eight', 'nine']
      const other = await account(page, management.origin, 'Other protocol', otherModels, 'anthropic-messages')
      const peer = await account(page, management.origin, 'Matching pool', ['shared'])
      const incoming = await account(page, management.origin, 'Incoming pool', ['shared'])
      const profile = { priority: -8, config_mode: 'shared', first_token_timeout_ms: 42000 }
      await api(page, '/models', 'POST', {
        model_id: 'shared',
        purpose: 'inference',
        targets: [
          ...otherModels.map((model, index) => ({
            backend_kind: 'provider',
            provider_id: other.id,
            model,
            priority: 10 - index,
          })),
          { backend_kind: 'provider', provider_id: peer.id, model: 'shared', ...profile },
        ],
      })
      await page.goto(`${management.origin}/admin/providers/${incoming.id}?view=models`)
      const activate = hasTouch ? 'tap' : 'click'
      await page.getByRole('button', { name: 'Batch bind', exact: true })[activate]()
      const dialog = page.getByRole('dialog', { name: 'Batch bind' })
      await dialog.getByRole('button', { name: 'Same-provider only' })[activate]()
      const trigger = dialog.locator('[data-slot="batch-bind-layer-trigger"]')
      await expect(trigger).toHaveText('Layer 10')
      await trigger[activate]()
      const listbox = page.getByRole('listbox', { name: 'Available layers' })
      const selected = listbox.getByRole('option', { selected: true, name: /Layer 10/ })
      await expect(selected).toBeFocused()
      await expect(selected).toBeInViewport({ ratio: 1 })
      expect(await listbox.evaluate((el) => el.scrollTop)).toBeGreaterThan(0)
      await expect(page.locator('[data-slot="batch-bind-layer-preview"]')).toContainText('Matching pool')
      await page.keyboard.press('Escape')
      await expect(selected).toBeHidden()
      const request = page.waitForRequest(
        (req) => req.url().endsWith('/api/v1/models/actions/bind-batch') && req.method() === 'POST',
      )
      await dialog.getByRole('button', { name: 'Bind (1)' })[activate]()
      expect((await request).postDataJSON().items).toMatchObject([{ route_id: 'shared', priority: -8 }])
      await expect(dialog).toBeHidden()
      const route = await api<Route>(page, '/models/shared')
      expect(route.targets.find((t) => t.backend_kind === 'provider' && t.provider_id === incoming.id)).toMatchObject(
        profile,
      )
    })
  })
}

test.describe('touch', () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true })
  test('batch binding previews multiple lanes before applying on touch', async ({ page, management }) => {
    const first = await account(page, management.origin, 'First pool', ['shared'])
    const second = await account(page, management.origin, 'Second pool', ['shared'])
    const incoming = await account(page, management.origin, 'Incoming pool', ['shared'])
    await api(page, '/models', 'POST', {
      model_id: 'shared',
      purpose: 'inference',
      targets: [
        { backend_kind: 'provider', provider_id: first.id, model: 'shared', priority: 10 },
        { backend_kind: 'provider', provider_id: second.id, model: 'shared', priority: -8 },
      ],
    })
    await page.goto(`${management.origin}/admin/providers/${incoming.id}?view=models`)
    await page.getByRole('button', { name: 'Batch bind', exact: true }).tap()
    const trigger = page.locator('[data-slot="batch-bind-layer-trigger"]')
    await trigger.tap()
    const popup = page.getByRole('dialog', { name: 'Choose layer for shared to shared' })
    const preview = popup.locator('[data-slot="batch-bind-layer-preview"]')
    await expect(preview).toContainText('First pool')
    await popup.getByRole('option', { name: /Layer 2/ }).tap()
    await expect(preview).toContainText('Second pool')
    await expect(preview).toContainText('Incoming pool')
    await expect(trigger).toHaveText('Layer 1')
    const apply = popup.getByRole('button', { name: 'Use Layer 2' })
    await expect(apply).toBeInViewport()
    await page.screenshot({ path: test.info().outputPath('batch-bind-touch.png'), animations: 'disabled' })
    await expect(popup).toBeInViewport({ ratio: 1 })
    expect(await popup.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
    await apply.tap()
    await expect(popup).toBeHidden()
    await expect(trigger).toHaveText('Layer 2')
  })
})
