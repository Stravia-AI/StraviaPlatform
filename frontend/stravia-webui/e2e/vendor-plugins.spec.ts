import { expect, test, type Page } from '@playwright/test'

import type {
  MarketplaceRelease,
  MarketplaceView,
  PluginPreview,
  PluginSourceSummary,
  PluginSummary,
} from '../src/lib/types'
import { prepareApp } from './prepare-app'

test.use({ locale: 'en-US', timezoneId: 'UTC' })

const source: PluginSourceSummary = {
  id: 'community',
  repository_id: 42,
  repository: 'example/plugins',
  url: 'https://github.com/example/plugins',
  official: false,
  public_key: 'public-key',
  fingerprint: 'abcdef',
  trust_revision: 1,
  enabled: true,
  include_prerelease: false,
  mirrored: false,
  checked_at: 1700000000,
  succeeded_at: 1700000000,
  error: null,
}
const release: MarketplaceRelease = {
  vendor_id: 'workbuddy',
  version: '2.0.0',
  display_name: 'WorkBuddy',
  description: 'Community plugin',
  authors: ['Example'],
  published_at: '2026-01-01T00:00:00Z',
  compatibility: { host_version_req: '>=1.0.0', wit_version: '1.0.0', canonical_format_version: 1 },
  artifact: {
    filename: 'workbuddy.wasm.zst',
    compression: 'zstd',
    media_type: 'application/zstd',
    size: 1024,
    sha256: 'a'.repeat(64),
  },
  component: { size: 2048, sha256: 'b'.repeat(64) },
  release_id: 10,
  release_tag: 'v2.0.0',
  release_url: 'https://github.com/example/plugins/releases/tag/v2.0.0',
  catalog_sha256: 'c'.repeat(64),
  compatible: true,
  conflict: false,
  incompatibility: null,
  prerelease: false,
}
const origin = {
  source_id: source.id,
  repository_id: source.repository_id,
  repository: source.repository,
  public_key_fingerprint: source.fingerprint,
  trust_revision: 1,
  release_id: 10,
  release_tag: release.release_tag,
  release_url: release.release_url,
  catalog_sha256: release.catalog_sha256,
  artifact_sha256: release.artifact.sha256,
}
const preview: PluginPreview = {
  id: 'preview-1',
  vendor_id: 'workbuddy',
  name: 'WorkBuddy',
  author: 'Example',
  previous_version: null,
  new_version: '2.0.0',
  target_source: 'marketplace',
  origin,
  previous_origin: null,
  is_downgrade: false,
  inherits_credentials: false,
  affected_providers: [],
  network_permissions: [],
  removed_network_permissions: [],
  discarded_data: [],
  affected_bindings: [],
  cancels_active_operations: false,
  active_operations: 0,
  affected_auth_sessions: 0,
}
const installed: PluginSummary = {
  vendor_id: 'workbuddy',
  name: 'WorkBuddy',
  version: '1.0.0',
  source: 'marketplace',
  origin,
  digest: 'b'.repeat(64),
  installed_at: 1700000000000,
  status: 'ready',
  error: null,
  builtin_version: null,
  capabilities: ['infer'],
  affected_bindings: [],
  pending_update: null,
}
const official: PluginSourceSummary = {
  ...source,
  id: 'official',
  repository_id: 1350654373,
  repository: 'Stravia-AI/StraviaPlatform',
  url: 'https://github.com/Stravia-AI/StraviaPlatform',
  official: true,
}
function view(update = false): MarketplaceView {
  return {
    refreshing: false,
    auto_updates: [],
    pending_auto_updates: [],
    sources: [source],
    entries: [
      {
        source_id: source.id,
        vendor_id: release.vendor_id,
        releases: [release],
        incomplete: false,
        conflict: false,
        latest: release,
        update: update ? release : null,
      },
    ],
    bundled: [],
    update_count: update ? 1 : 0,
  }
}
async function mockMarketplace(page: Page, plugins: PluginSummary[] = [], update = false): Promise<void> {
  await prepareApp(page)
  await page.route('**/api/v1/vendor-plugins', (route) => route.fulfill({ json: { data: plugins } }))
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: view(update) } }))
  await page.route('**/api/v1/plugin-marketplace/refresh', (route) => route.fulfill({ json: { data: view(update) } }))
}

async function mockSourceSwitch(
  page: Page,
  allowSave: (input: { auto_update?: boolean }) => Promise<boolean> = () => Promise.resolve(true),
) {
  let current: PluginSourceSummary = { ...source }
  await page.route(/\/api\/v1\/plugin-sources(?:\/community)?$/, async (route) => {
    if (route.request().method() === 'GET') return route.fulfill({ json: { data: [current] } })
    expect(route.request().method()).toBe('PATCH')
    const input = route.request().postDataJSON() as { auto_update?: boolean }
    expect(Object.keys(input)).toEqual(['auto_update'])
    if (!(await allowSave(input))) {
      return route.fulfill({ status: 503, json: { message: 'Source storage unavailable' } })
    }
    current = { ...current, auto_update: input.auto_update }
    return route.fulfill({ json: { data: current } })
  })
}

const autoUpdateSwitch = (page: Page) =>
  page.getByRole('dialog').getByRole('switch', { name: 'Auto-update', exact: true })

test('automatic-update switch defaults off for each source and persists through the plugin sources sheet', async ({
  page,
}) => {
  await mockMarketplace(page)
  const { promise: pending, resolve: finishSave } = Promise.withResolvers<void>()
  const saves: boolean[] = []
  await mockSourceSwitch(page, async (input) => {
    saves.push(input.auto_update!)
    if (saves.length === 1) await pending
    return true
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  const toggle = autoUpdateSwitch(page)
  await expect(toggle).not.toBeChecked()
  await toggle.click()
  // 开关只反映服务端已确认的值：保存期间不提前显示为开启。
  await expect(toggle).toBeDisabled()
  await expect(toggle).not.toBeChecked()
  finishSave()
  await expect(toggle).toBeChecked()
  await page.reload()
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  await expect(autoUpdateSwitch(page)).toBeChecked()
  await autoUpdateSwitch(page).click()
  await expect(autoUpdateSwitch(page)).not.toBeChecked()
  expect(saves).toEqual([true, false])
})

test('automatic-update switch keeps the confirmed state after a failed save and can be retried', async ({ page }) => {
  await mockMarketplace(page)
  let fail = true
  await mockSourceSwitch(page, () => Promise.resolve(!fail))
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  const dialog = page.getByRole('dialog')
  const toggle = autoUpdateSwitch(page)
  await toggle.click()
  await expect(dialog.getByRole('alert')).toContainText('Request failed')
  await expect(toggle).toBeEnabled()
  await expect(toggle).not.toBeChecked()
  fail = false
  await toggle.click()
  await expect(toggle).toBeChecked()
  await expect(dialog.getByRole('alert')).toHaveCount(0)
})

test('source commit locks switches until a successful complete GET replaces the stale source', async ({ page }) => {
  await mockMarketplace(page)
  let writes = 0
  let recover = false
  await page.route(/\/api\/v1\/plugin-sources(?:\/community)?$/, (route) => {
    if (route.request().method() === 'PATCH') {
      writes++
      return route.fulfill({ status: 500, json: { commit_state: 'committed', message: 'Reload source' } })
    }
    if (writes && !recover) return route.fulfill({ status: 503, json: { message: 'Unavailable' } })
    return route.fulfill({ json: { data: [{ ...source, auto_update: recover, include_prerelease: recover }] } })
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  const toggle = autoUpdateSwitch(page)
  await toggle.click()
  await expect(toggle).toBeDisabled()
  const retry = page.getByRole('dialog').getByRole('button', { name: /retry/i })
  await expect(retry).toBeEnabled()
  recover = true
  await retry.click()
  await expect(toggle).toBeEnabled()
  await expect(toggle).toBeChecked()
  await expect(page.getByRole('dialog').getByRole('switch').last()).toBeChecked()
  expect(writes).toBe(1)
})

test('truncated PATCH requires a valid readback with unique sources and valid preview fields', async ({ page }) => {
  await mockMarketplace(page, [installed], true)
  let writes = 0
  let reads = 0
  const invalid = [
    { sources: [source, source] },
    { plugins: [{ ...installed, pending_update: { ...preview, retired_channel_providers: false } }] },
    { plugins: [installed, installed] },
    { market: { ...view(), sources: [source, source] } },
    { market: { ...view(), entries: [view().entries[0], view().entries[0]] } },
    { plugins: [{ ...installed, icon_svg: 1 }] },
    {
      market: {
        ...view(),
        bundled: [{ vendor_id: 'other', name: 'Other', version: '1', pending_update: null, icon_svg: false }],
      },
    },
    { market: { ...view(), entries: [{ ...view().entries[0], latest: { ...release, description: false } }] } },
  ]
  let step = 0
  await page.route('**/api/v1/plugin-sources/community', (route) => {
    writes++
    return route.fulfill({ contentType: 'application/json', body: '{"data":' })
  })
  await page.route('**/api/v1/plugin-sources', (route) => {
    if (writes) reads++
    return route.fulfill({
      json: { data: (writes && invalid[step]?.sources) || [{ ...source, auto_update: !!writes }] },
    })
  })
  await page.route('**/api/v1/vendor-plugins', (route) =>
    route.fulfill({ json: { data: (writes && invalid[step]?.plugins) || [installed] } }),
  )
  await page.route('**/api/v1/plugin-marketplace', (route) =>
    route.fulfill({ json: { data: (writes && invalid[step]?.market) || view(true) } }),
  )
  await page.goto('/admin/vendor-plugins')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  const toggle = autoUpdateSwitch(page)
  await toggle.click()
  const retry = page.getByRole('dialog').getByRole('button', { name: 'Retry' })
  for (; step < invalid.length;) {
    await expect.poll(() => reads).toBe(step + 1)
    await expect(retry).toBeEnabled()
    await expect(toggle).toBeDisabled()
    await expect(toggle).not.toBeChecked()
    step++
    await retry.click()
  }
  await expect(toggle).toBeEnabled()
  await expect(toggle).toBeChecked()
  expect(writes).toBe(1)
})

test('late source conflict stays on its row across concurrent edits and another delete dialog', async ({ page }) => {
  await mockMarketplace(page)
  const second = { ...source, id: 'second', repository: 'other/repo', repository_id: 43 }
  const late = Promise.withResolvers<void>()
  await page.route('**/api/v1/plugin-sources', (route) => route.fulfill({ json: { data: [source, second] } }))
  await page.route('**/api/v1/plugin-sources/community', async (route) => {
    await late.promise
    await route.fulfill({ status: 409, json: { message: 'First source changed', commit_state: 'none' } })
  })
  await page.route('**/api/v1/plugin-sources/second', (route) =>
    route.fulfill({ status: 400, json: { message: 'Second source rejected', commit_state: 'none' } }),
  )
  await page.goto('/admin/vendor-plugins')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  const rows = page.getByRole('dialog').locator('section')
  const toggles = autoUpdateSwitch(page)
  await toggles.first().click()
  await toggles.last().click()
  await expect(rows.last()).toContainText('Request failed')
  await rows.last().getByRole('button', { name: 'Remove source' }).click()
  const remove = page.getByRole('alertdialog')
  await expect(remove).toContainText(second.repository)
  late.resolve()
  await expect(rows.first().getByRole('alert')).toHaveText('Request failed')
  await expect(remove.getByRole('alert')).toHaveCount(0)
  await remove.getByRole('button', { name: 'Cancel' }).click()
  await expect(rows.first().getByRole('alert')).toHaveText('Request failed')
  await expect(rows.last().getByRole('alert')).toHaveText('Request failed')
  const afterClose = Promise.withResolvers<void>()
  await page.route('**/api/v1/plugin-sources/community', async (route) => {
    await afterClose.promise
    await route.fulfill({ status: 409, json: { message: 'Old sheet conflict', commit_state: 'none' } })
  })
  await toggles.first().click()
  await expect(toggles.first()).toBeDisabled()
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  await expect(toggles.first()).toBeDisabled()
  afterClose.resolve()
  await expect(toggles.first()).toBeEnabled()
  await expect(page.getByRole('dialog').getByRole('alert')).toHaveCount(0)
})

test('a source PATCH keeps another installation locked across previous failed, preparing and mismatched reads', async ({
  page,
}) => {
  await page.clock.install()
  await mockMarketplace(page, [installed], true)
  const catalog = view(true)
  catalog.sources = [{ ...source, auto_update: true }, official]
  const status = {
    vendor_id: installed.vendor_id,
    source_id: source.id,
    installed_version: installed.version,
    target_version: release.version,
    state: 'failed' as const,
    reason: null,
  }
  catalog.auto_updates = [status]
  const finish = Promise.withResolvers<void>()
  let version = installed.version
  let reads = 0
  await page.route('**/api/v1/plugin-sources', (route) => route.fulfill({ json: { data: catalog.sources } }))
  await page.route('**/api/v1/plugin-sources/official', async (route) => {
    await finish.promise
    catalog.sources[1] = { ...official, auto_update: true }
    catalog.pending_auto_updates = [installed.vendor_id]
    await route.fulfill({ json: { data: catalog.sources[1] } })
  })
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.route('**/api/v1/vendor-plugins', (route) => {
    reads++
    return route.fulfill({ json: { data: [{ ...installed, version }] } })
  })
  await page.goto('/admin/vendor-plugins')
  const update = page.getByRole('button', { name: 'Update', exact: true })
  await expect(update).toBeEnabled()
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  await autoUpdateSwitch(page).last().click()
  await page.keyboard.press('Escape')
  await expect(update).toBeDisabled()
  finish.resolve()
  // 等到普通写锁已释放；首轮 GET 仍展示上一次失败，不能据此开放安装操作。
  await expect(page.getByRole('button', { name: 'Check updates' })).toBeEnabled()
  await expect(page.getByText('Update failed', { exact: true })).toBeVisible()
  await expect(update).toBeDisabled()
  catalog.pending_auto_updates = []
  catalog.auto_updates = [{ ...status, state: 'preparing' }]
  await page.clock.fastForward(2100)
  await expect(page.getByText('Preparing automatic update', { exact: true })).toBeVisible()
  await expect(update).toBeDisabled()
  const before = reads
  catalog.auto_updates = [{ ...status, installed_version: '1.1.0' }]
  await page.clock.fastForward(2100)
  await expect.poll(() => reads).toBeGreaterThan(before)
  await expect(page.getByText('Preparing automatic update', { exact: true })).toHaveCount(0)
  await expect(update).toBeDisabled()
  version = '1.1.0'
  await page.clock.fastForward(15100)
  await expect(page.getByLabel('Current version').first()).toHaveText(version)
  await expect(update).toBeEnabled()
})

test('manual install on an automatic source immediately allows uninstall without an evaluation record', async ({
  page,
}) => {
  await mockMarketplace(page)
  const catalog = view()
  catalog.sources = [{ ...source, auto_update: true }]
  let confirmed = false
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.route('**/api/v1/vendor-plugins', (route) =>
    route.fulfill({ json: { data: confirmed ? [{ ...installed, version: release.version }] : [] } }),
  )
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) =>
    route.fulfill({ contentType: 'text/event-stream', body: `event: preview\ndata: ${JSON.stringify(preview)}\n\n` }),
  )
  await page.route('**/api/v1/vendor-plugins/confirm', (route) => {
    confirmed = true
    return route.fulfill({ json: { data: { ...installed, version: release.version } } })
  })
  await page.goto('/admin/vendor-plugins')
  await page.getByRole('button', { name: 'Install', exact: true }).click()
  await page
    .getByRole('dialog')
    .getByRole('button', { name: /install/i })
    .last()
    .click()
  await expect(page.getByLabel('Current version')).toHaveText(release.version)
  await page.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
  const uninstall = page.getByRole('menuitem', { name: /Uninstall plugin/ })
  await expect(uninstall).toBeEnabled()
  await uninstall.click()
  await expect(page.getByRole('alertdialog')).toContainText('WorkBuddy')
})

test('source A stale does not freeze source B and a remount cannot unlock the affected installation', async ({
  page,
}) => {
  await mockMarketplace(page, [installed], true)
  let saved = false
  let empty = true
  let reads = 0
  await page.route('**/api/v1/plugin-sources', (route) =>
    route.fulfill({ json: { data: [{ ...source, auto_update: saved }, official] } }),
  )
  await page.route('**/api/v1/plugin-sources/community', (route) => {
    saved = true
    return route.fulfill({ json: { data: { ...source, auto_update: true } } })
  })
  await page.route('**/api/v1/vendor-plugins', (route) => {
    if (saved && empty) {
      reads++
      return route.fulfill({ contentType: 'application/json', body: reads === 1 ? '' : '{}' })
    }
    return route.fulfill({ json: { data: [{ ...installed, version: saved ? '2.0.0' : '1.0.0' }] } })
  })
  await page.goto('/admin/vendor-plugins')
  const open = page.getByRole('button', { name: 'Plugin sources' })
  const update = page.getByRole('button', { name: 'Update', exact: true })
  await expect(update).toBeEnabled()
  await open.click()
  const toggles = autoUpdateSwitch(page)
  await toggles.first().click()
  const retry = page.getByRole('dialog').getByRole('button', { name: 'Retry' })
  await expect(retry).toBeVisible()
  await expect(toggles.first()).toBeDisabled()
  await expect(toggles.last()).toBeEnabled()
  await page.keyboard.press('Escape')
  await expect(update).toBeDisabled()
  await page.locator('a[href$="/providers"]').first().click()
  await expect(page).toHaveURL(/\/providers$/)
  await page.goBack()
  await expect(update).toBeDisabled()
  await open.click()
  await expect(toggles.first()).toBeDisabled()
  await retry.click()
  await expect.poll(() => reads).toBe(2)
  await expect(toggles.first()).toBeDisabled()
  empty = false
  await retry.click()
  await expect(toggles.first()).toBeEnabled()
  await expect(toggles.first()).toBeChecked()
  await page.keyboard.press('Escape')
  await expect(page.getByLabel('Current version').first()).toHaveText('2.0.0')
})

test('a missing source list after refresh keeps that source locked until all snapshots arrive', async ({ page }) => {
  await mockMarketplace(page, [installed], true)
  let refreshed = false
  const installedRead = Promise.withResolvers<void>()
  await page.route('**/api/v1/plugin-sources', (route) =>
    route.fulfill({ json: refreshed ? {} : { data: [source, official] } }),
  )
  await page.route('**/api/v1/plugin-marketplace/refresh', (route) => {
    refreshed = true
    return route.fulfill({ json: { data: view(true) } })
  })
  await page.route('**/api/v1/vendor-plugins', async (route) => {
    if (refreshed) await installedRead.promise
    await route.fulfill({ json: { data: [installed] } })
  })
  await page.goto('/admin/vendor-plugins')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  const dialog = page.getByRole('dialog')
  await dialog
    .getByRole('button', { name: /Check source/i })
    .first()
    .click()
  const retry = dialog.getByRole('button', { name: 'Retry' })
  await expect(retry).toBeVisible()
  await expect(autoUpdateSwitch(page).first()).toBeDisabled()
  await expect(autoUpdateSwitch(page).last()).toBeEnabled()
  refreshed = false
  await retry.click()
  installedRead.resolve()
  await expect(autoUpdateSwitch(page).first()).toBeEnabled()
})

test('late plugin readback cannot close a different review or consume its conflict', async ({ page }) => {
  const first = { ...bundledBase, source: 'local' as const }
  const second = { ...first, vendor_id: 'second', name: 'Second plugin' }
  await mockMarketplace(page, [first, second])
  const read = Promise.withResolvers<void>()
  let commits = 0
  await page.route('**/api/v1/vendor-plugins', async (route) => {
    if (commits === 1) await read.promise
    await route.fulfill({ json: { data: [first, second] } }).catch(() => {})
  })
  await page.route('**/api/v1/vendor-plugins/*/restore', (route) => {
    const item = route.request().url().endsWith('/base/restore') ? bundledBase : second
    return route.fulfill({
      json: {
        data: {
          ...preview,
          id: item.vendor_id,
          vendor_id: item.vendor_id,
          name: item.name,
          target_source: 'builtin',
          origin: null,
        },
      },
    })
  })
  await page.route('**/api/v1/vendor-plugins/confirm', (route) => {
    commits++
    return route.fulfill({
      status: commits === 1 ? 500 : 409,
      json:
        commits === 1
          ? { commit_state: 'unknown', message: 'Reload the plugin' }
          : { code: 'version_conflict', commit_state: 'none', message: 'Second plugin changed' },
    })
  })
  await page.goto('/vendor-plugins')
  const dialog = page.getByRole('dialog')
  for (const name of ['Base', 'Second plugin']) {
    await page.getByRole('button', { name, exact: true }).first().click()
    await dialog
      .getByRole('button', { name: /restore/i })
      .last()
      .click()
    const apply = page
      .getByRole('dialog')
      .last()
      .getByRole('button', { name: /apply|install/i })
      .last()
    await expect(apply).toBeVisible()
    if (commits === 1) {
      read.resolve()
      await expect(dialog.last()).toContainText('Second plugin')
    }
    await apply.click()
    await expect(dialog).toHaveCount(0)
  }
  const conflictToast = page
    .locator('[data-sonner-toast]')
    .filter({ hasText: 'This version has conflicting content and cannot be installed.' })
  await expect(conflictToast).toBeVisible()
  await expect(conflictToast).not.toContainText('Second plugin changed')
  expect(commits).toBe(2)
})

test('automatic-update completion refreshes the installed version without a success toast', async ({ page }) => {
  await page.clock.install()
  await mockMarketplace(page, [installed])
  let current = installed
  const catalog = view()
  catalog.auto_updates = [
    {
      vendor_id: installed.vendor_id,
      source_id: source.id,
      installed_version: installed.version,
      target_version: release.version,
      state: 'preparing',
      reason: null,
    },
  ]
  await page.route('**/api/v1/vendor-plugins', (route) => route.fulfill({ json: { data: [current] } }))
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.goto('/vendor-plugins')
  const row = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(row).toContainText('Preparing automatic update')
  current = { ...installed, version: release.version }
  catalog.auto_updates[0] = {
    ...catalog.auto_updates[0],
    installed_version: release.version,
    target_version: null,
    state: 'up_to_date',
  }
  await page.clock.fastForward(2_100)
  await expect(row.getByText('1.0.0', { exact: true })).toHaveCount(0)
  await expect(row.getByLabel('Current version')).toHaveText('2.0.0')
  await expect(row.getByText('2.0.0', { exact: true })).toHaveCount(1)
  await expect(row).toContainText('Ready')
  await expect(row).not.toContainText('Preparing automatic update')
  await expect(page.locator('[data-sonner-toast]')).toHaveCount(0)
})

test('plugin preview uses the Chinese dialog close label', async ({ page }) => {
  await mockMarketplace(page)
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) =>
    route.fulfill({ contentType: 'text/event-stream', body: `event: preview\ndata: ${JSON.stringify(preview)}\n\n` }),
  )
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: '安装', exact: true }).click()
  await expect(page.getByRole('dialog').getByRole('button', { name: '关闭', exact: true })).toBeVisible()
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`automatic-update switch is labeled and operable in ${locale}`, async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 900 })
    await mockMarketplace(page)
    await mockSourceSwitch(page)
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    await page.goto('/vendor-plugins')
    await page.getByRole('button', { name: locale === 'en-US' ? 'Plugin sources' : '插件来源' }).click()
    const dialog = page.getByRole('dialog')
    await expect(dialog.locator('[data-slot="sheet-close"]')).toHaveAccessibleName(
      locale === 'en-US' ? 'Close' : '关闭',
    )
    const toggle = dialog.getByRole('switch', { name: locale === 'en-US' ? 'Auto-update' : '自动更新', exact: true })
    await expect(toggle).not.toBeChecked()
    await toggle.focus()
    await page.keyboard.press('Space')
    await expect(toggle).toBeChecked()
    await expect(dialog.getByRole('alert')).toHaveCount(0)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
  })
  const cases = [
    { state: 'preparing', code: null, en: 'Preparing automatic update', zh: '正在准备自动更新' },
    {
      state: 'manual_required',
      code: 'data_reset_required',
      en: 'Needs confirmation',
      zh: '需要人工确认',
      enReason: /Discards connection data or interrupts active requests/,
      zhReason: /会丢弃连接数据或中断进行中的请求/,
    },
    {
      state: 'manual_required',
      code: 'retired_channel_in_use',
      en: 'Needs confirmation',
      zh: '需要人工确认',
      enReason: /delete those connections in Providers, then preview again/,
      zhReason: /删除列出的连接，再重新预览/,
    },
    {
      state: 'manual_required',
      code: 'network_permission_expansion',
      en: 'Needs confirmation',
      zh: '需要人工确认',
      enReason: /Requests broader outbound access/,
      zhReason: /需要扩大出站授权/,
    },
    {
      state: 'host_incompatible',
      code: 'host_incompatible',
      en: 'New version · Update Stravia first',
      zh: '有新版，需先升级 Stravia',
      enReason: /This Stravia version cannot run this plugin version/,
      zhReason: /当前 Stravia 版本无法运行此插件版本/,
    },
    {
      state: 'failed',
      code: 'network',
      en: 'Update failed',
      zh: '更新失败',
      enReason: /Could not reach the source/,
      zhReason: /无法连接来源/,
    },
    {
      state: 'failed',
      code: 'install_failed',
      en: 'Update failed',
      zh: '更新失败',
      enReason: /storage and connection settings/,
      zhReason: /存储和连接设置/,
    },
  ] as const
  for (const scenario of cases) {
    test(`automatic-update ${scenario.state} ${scenario.code} shows blocked target instead of latest in ${locale}`, async ({
      page,
    }) => {
      await mockMarketplace(page, [installed])
      await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
      const catalog = view()
      catalog.entries[0].latest = { ...release, version: installed.version }
      catalog.auto_updates = [
        {
          vendor_id: installed.vendor_id,
          source_id: source.id,
          installed_version: installed.version,
          target_version: '2.0.0',
          state: scenario.state,
          reason: scenario.code ? { code: scenario.code, message: 'Automatic update blocked' } : null,
        },
      ]
      await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
      await page.goto('/vendor-plugins')
      const row = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
      await expect(row).toContainText(locale === 'en-US' ? scenario.en : scenario.zh)
      await expect(row).toContainText(locale === 'en-US' ? 'Target version: 2.0.0' : '目标版本: 2.0.0')
      await expect(row.getByText('1.0.0', { exact: true }).first()).toBeVisible()
      await expect(row).not.toContainText(locale === 'en-US' ? 'Ready' : '已就绪')
      if ('enReason' in scenario) {
        await expect(row).toContainText(locale === 'en-US' ? scenario.enReason : scenario.zhReason)
      }
      await page.getByRole('tab', { name: locale === 'en-US' ? /updates/i : '有更新' }).click()
      await expect(row).toBeVisible()
      await page.setViewportSize({ width: 320, height: 900 })
      const mobile = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
      await expect(mobile).toContainText(locale === 'en-US' ? scenario.en : scenario.zh)
      await expect(mobile).toContainText('2.0.0')
    })
  }
}

test('a target the current host cannot run leaves no manual update action', async ({ page }) => {
  await mockMarketplace(page, [installed], true)
  const catalog = view(true)
  catalog.auto_updates = [
    {
      vendor_id: installed.vendor_id,
      source_id: source.id,
      installed_version: installed.version,
      target_version: release.version,
      state: 'host_incompatible',
      reason: { code: 'host_incompatible', message: 'Automatic update blocked' },
    },
  ]
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.goto('/vendor-plugins')
  const row = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(row).toContainText('New version · Update Stravia first')
  // 手动重试同一目标只会复现准入失败：行内保留状态说明，不提供注定失败的动作。
  await expect(row.getByRole('button', { name: 'Update', exact: true })).toBeDisabled()
  const incompatible = { ...release, vendor_id: 'legacy', display_name: 'Legacy', compatible: false }
  catalog.entries.push(
    { ...catalog.entries[0], vendor_id: 'legacy', latest: null, releases: [incompatible], update: null },
    { ...catalog.entries[0], vendor_id: 'other', update: null },
  )
  await page.reload()
  const legacy = page.getByRole('listitem').filter({ hasText: 'Legacy' })
  await expect(legacy.getByRole('status')).toHaveText('Update Stravia first')
  await expect(page.getByRole('tab', { name: 'Updates 1' })).toBeVisible()
  await page.getByRole('button', { name: 'Filters', exact: true }).click()
  await expect(page.getByRole('button', { name: 'Update Stravia first 2' })).toBeVisible()
  // 目录候选与被阻塞的目标不是同一版本时，行内动作不受影响。
  catalog.entries.splice(1)
  catalog.entries[0].latest = { ...release, version: installed.version }
  catalog.entries[0].update = null
  await page.reload()
  await row.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
  await expect(page.getByRole('menuitem', { name: /Download and reinstall/ })).toBeEnabled()
})

test('marketplace browsing, search and installed filters use the cached catalog', async ({ page }) => {
  await mockMarketplace(page)
  await page.goto('/vendor-plugins')
  await expect(page.getByRole('heading', { name: 'Vendor plugins' })).toBeVisible()
  await expect(page.getByText('WorkBuddy').first()).toBeVisible()
  await expect(page.getByText('example/plugins').first()).toBeVisible()
  const search = page.getByRole('searchbox', { name: /search plugins/i }).or(page.getByPlaceholder(/search plugins/i))
  await search.fill('not-a-plugin')
  await expect(page.getByText('WorkBuddy')).toHaveCount(0)
  await search.fill('workbuddy')
  await expect(page.getByText('WorkBuddy').first()).toBeVisible()
  await search.clear()
  await page.getByRole('button', { name: 'Filters', exact: true }).click()
  await page.getByRole('combobox', { name: /source/i }).click()
  await page.getByRole('option', { name: /example\/plugins/i }).click()
  await page.getByRole('button', { name: /View results/ }).click()
  await expect(page.getByText('WorkBuddy').first()).toBeVisible()
  await page.getByRole('tab', { name: /installed/i }).click()
  await expect(page.getByText('WorkBuddy')).toHaveCount(0)
})

async function twoSources(page: Page) {
  await mockMarketplace(page, [installed], true)
  const catalog = view(true)
  catalog.sources.push(official)
  catalog.entries.push({ ...catalog.entries[0], source_id: official.id, update: null })
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.goto('/admin/vendor-plugins')
}

test('only the current plugin source compares versions; alternatives explain replacement', async ({ page }) => {
  await twoSources(page)
  const rows = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  const current = rows.filter({ hasText: 'Installed from this source' })
  await expect(current.getByRole('button', { name: 'Update', exact: true })).toBeEnabled()
  await expect(current.getByLabel('Current version')).toHaveText('1.0.0')
  await expect(current.getByRole('status')).toHaveText('Update to 2.0.0 available')
  const candidate = rows.filter({ hasText: official.repository })
  await expect(candidate).toContainText('Will replace example/plugins')
  await expect(candidate).not.toContainText('1.0.0')
  await expect(candidate.getByLabel('Candidate version')).toHaveText('2.0.0')
  await candidate.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
  await expect(page.getByRole('menuitem', { name: /Change installation source/ })).toBeEnabled()
  await page.keyboard.press('Escape')
  await expect(candidate).not.toContainText('KiB')
  await candidate.getByLabel('Candidate version').click()
  const detail = page.getByRole('dialog', { name: 'WorkBuddy' })
  await expect(detail).toContainText(official.repository)
  await expect(detail).toContainText('1 KiB')
})

test('search and removable source filters operate inside the repository and tab', async ({ page }) => {
  await twoSources(page)
  const search = page.getByPlaceholder(/Search plugins/)
  await search.fill('Ｗｏｒｋ  2.0.0')
  const rows = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(rows).toHaveCount(2)
  await page.getByRole('button', { name: 'Filters' }).click()
  await page.getByRole('button', { name: 'Official source 1' }).click()
  await page.getByRole('button', { name: 'View results (1)' }).click()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(rows).toHaveCount(1)
  await expect(rows).toContainText('Will replace example/plugins')
  await page.getByRole('button', { name: 'Official source 1' }).click()
  await expect(rows).toHaveCount(2)
  await search.fill('work EXAMPLE')
  await expect(rows).toHaveCount(1)
  await expect(rows).toContainText('Installed from this source')
  await page.getByRole('button', { name: 'Filters', exact: true }).click()
  await page.getByRole('combobox', { name: 'All sources' }).click()
  await page.getByRole('option', { name: official.repository }).click()
  await page.getByRole('button', { name: /View results/ }).click()
  await expect(rows).toHaveCount(1)
  await expect(rows).toContainText('Will replace example/plugins')
  await expect(page.getByRole('tab', { name: 'Updates 0' })).toBeVisible()
  await search.fill('not-a-match')
  await page.getByRole('button', { name: 'Clear search and filters' }).click()
  await expect(rows).toHaveCount(1)
  await expect(rows).toContainText(official.repository)
  await page.getByRole('tab', { name: 'Installed' }).click()
  await expect(rows).toHaveCount(0)
  await page.getByRole('tab', { name: 'Updates' }).click()
  await expect(rows).toHaveCount(0)
})

test('version status intersects source type and keyboard replacement stops at review', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 780 })
  const previous = { ...origin, repository: 'example/' + 'unbroken'.repeat(12) }
  await mockMarketplace(page, [{ ...installed, origin: previous }], true)
  const catalog = view(true)
  catalog.sources[0] = { ...source, repository: previous.repository }
  catalog.sources.push(official)
  catalog.entries.push({ ...catalog.entries[0], source_id: official.id, update: null })
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  let confirmed = false
  await page.route('**/api/v1/vendor-plugins/confirm', (route) => {
    confirmed = true
    return route.abort()
  })
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) => {
    expect(route.request().postDataJSON()).toMatchObject({
      source_id: official.id,
      vendor_id: installed.vendor_id,
      version: release.version,
    })
    const next = {
      ...preview,
      origin: {
        ...origin,
        source_id: official.id,
        repository: official.repository,
        repository_id: official.repository_id,
      },
      previous_origin: previous,
      previous_version: installed.version,
    }
    return route.fulfill({
      contentType: 'text/event-stream',
      body: `event: preview\ndata: ${JSON.stringify(next)}\n\n`,
    })
  })
  await page.goto('/admin/vendor-plugins')
  const menu = page.getByRole('main').getByRole('button', { name: 'More actions', exact: true })
  await menu.press('Enter')
  await expect(page.getByRole('menuitem', { name: 'Import a plugin' })).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(menu).toBeFocused()
  const filters = page.getByRole('button', { name: 'Filters', exact: true })
  await filters.click()
  const panel = page.getByRole('dialog')
  await panel.getByRole('button', { name: 'Available 1', exact: true }).click()
  await expect(panel.getByRole('button', { name: 'Other source 0' })).toBeDisabled()
  await panel.getByRole('button', { name: 'Official source 1' }).click()
  await panel.getByRole('button', { name: 'View results (1)' }).click()
  await expect(panel).toHaveCount(0)
  await expect(filters).toBeFocused()
  const row = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  const impact = row.getByText('Will replace ' + previous.repository)
  const replace = row.getByRole('button', { name: 'Actions for WorkBuddy' })
  await expect(impact).toBeVisible()
  const bounds = await impact.boundingBox()
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(320)
  expect(bounds!.y + bounds!.height).toBeLessThanOrEqual((await replace.boundingBox())!.y)
  await replace.press('Enter')
  await page.getByRole('menuitem', { name: /Change installation source/ }).press('Enter')
  await expect(panel).toContainText(previous.repository)
  await expect(panel).toContainText(official.repository)
  await expect(panel.getByRole('button', { name: 'Cancel' })).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(panel).toHaveCount(0)
  expect(confirmed).toBe(false)
})

test('a repository candidate names the filtered-out local installation it replaces', async ({ page }) => {
  await mockMarketplace(page, [{ ...installed, origin: null, source: 'local' }])
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Filters', exact: true }).click()
  await page.getByRole('combobox', { name: /source/i }).click()
  await page.getByRole('option', { name: source.repository }).click()
  await page.getByRole('button', { name: /View results/ }).click()
  const candidate = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(candidate).toContainText('Will replace Local')
  await candidate.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
  await expect(page.getByRole('menuitem', { name: /Change installation source/ })).toBeEnabled()
  await page.keyboard.press('Escape')
})

test('local and official copies share one installed row without silently changing origin', async ({ page }) => {
  const local = { ...installed, source: 'local' as const, origin: null, version: release.version }
  await mockMarketplace(page, [local])
  const catalog = view()
  catalog.sources = [official]
  catalog.entries[0].source_id = official.id
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) => {
    expect(route.request().postDataJSON()).toMatchObject({
      source_id: official.id,
      vendor_id: local.vendor_id,
      version: local.version,
    })
    const next = {
      ...preview,
      previous_version: local.version,
      origin: {
        ...origin,
        source_id: official.id,
        repository: official.repository,
        repository_id: official.repository_id,
      },
    }
    return route.fulfill({
      contentType: 'text/event-stream',
      body: `event: preview\ndata: ${JSON.stringify(next)}\n\n`,
    })
  })
  await page.goto('/admin/vendor-plugins')
  const row = page.getByRole('listitem').filter({ hasText: local.name })
  await expect(row).toHaveCount(1)
  await expect(row).not.toContainText(official.repository)
  await expect(row.getByText('Local import', { exact: true })).toBeVisible()
  await expect(row.getByText('Ready', { exact: true })).toBeVisible()
  await expect(row.getByText(local.version, { exact: true })).toHaveCount(1)
  await expect(row).not.toContainText('Installed from this source')
  await page.getByRole('tab', { name: /updates/i }).click()
  await expect(row).toHaveCount(0)
  await page.getByRole('tab', { name: 'Installed' }).click()
  await page.getByPlaceholder(/Search plugins/).fill('local')
  await page.setViewportSize({ width: 320, height: 700 })
  await row.getByText('Local import', { exact: true }).click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toContainText('Local file; publisher not verified.')
  await dialog.getByRole('button', { name: 'Close' }).click()
  await row.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
  await page.getByRole('menuitem', { name: /Change installation source/ }).click()
  await page.getByRole('button', { name: /Stravia-AI/ }).click()
  await expect(dialog).toContainText(official.repository)
  await expect(dialog).toContainText('Local')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await expect(row.getByText('Local import', { exact: true })).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0)
})

test('host-blocked updates align with local and bundled rows regardless of their actions', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  const bundled = { ...installed, source: 'builtin' as const, origin: null, builtin_version: installed.version }
  const local = {
    ...bundled,
    vendor_id: 'local',
    name: 'Local plugin',
    source: 'local' as const,
    builtin_version: null,
  }
  const base = { ...bundled, vendor_id: 'base', name: 'Stravia Base Providers' }
  await mockMarketplace(page, [bundled, local, base])
  const catalog = view()
  catalog.sources = [official]
  catalog.entries = [bundled, local].map(({ vendor_id, name, version }) => {
    const newest = { ...release, vendor_id, display_name: name, compatible: false }
    const latest = { ...release, vendor_id, display_name: name, version }
    return { ...catalog.entries[0], source_id: official.id, vendor_id, releases: [newest, latest], latest }
  })
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.goto('/vendor-plugins')
  const rows = page.locator('[data-resource-row]')
  await expect(rows).toHaveCount(1)
  await page.getByRole('button', { name: /官方内置/ }).click()
  await expect(rows).toHaveCount(3)
  await page.evaluate(() => document.fonts.ready)
  for (const width of [1440, 640, 320]) {
    await page.setViewportSize({ width, height: 900 })
    const positions = await rows.evaluateAll((cells) =>
      cells.map((cell) => cell.querySelector('[data-row-primary]')!.getBoundingClientRect().x),
    )
    expect(new Set(positions).size).toBe(1)
    const baseRow = rows.filter({ hasText: base.name })
    expect((await baseRow.getByText('官方内置 · base').boundingBox())!.x).toBe(
      (await baseRow.getByRole('button', { name: base.name, exact: true }).boundingBox())!.x,
    )
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  }
  await expect(rows.getByText('有新版，需先升级 Stravia')).toHaveCount(2)
  await expect(rows.filter({ hasText: base.name }).getByRole('status')).toHaveText('已就绪')
  await page.getByRole('tab', { name: '有更新 2' }).click()
  await expect(rows).toHaveCount(2)
  await expect(rows.getByRole('button', { name: /管理/ })).toHaveCount(2)
})

test('bundled plugins share the official catalog row without merging other sources', async ({ page }) => {
  const catalog = view()
  catalog.sources.push(official)
  catalog.entries.push({ ...catalog.entries[0], source_id: official.id })
  await prepareApp(page)
  await page.route('**/api/v1/vendor-plugins', (route) =>
    route.fulfill({ json: { data: [{ ...installed, source: 'builtin', origin: null, builtin_version: '1.0.0' }] } }),
  )
  await page.route('**/api/v1/plugin-marketplace', (route) => route.fulfill({ json: { data: catalog } }))
  await page.route('**/api/v1/plugin-marketplace/refresh', (route) => route.fulfill({ json: { data: catalog } }))

  await page.goto('/vendor-plugins')
  const rows = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(rows).toHaveCount(1)
  await page.getByRole('button', { name: /Official built-ins/ }).click()
  await expect(rows).toHaveCount(2)
  const officialRow = page.getByRole('list', { name: 'Official built-in' }).getByRole('listitem')
  await expect(officialRow).not.toContainText(official.repository)
  await expect(officialRow.getByLabel('Current version')).toHaveText('1.0.0')
  await expect(officialRow.getByRole('status')).toHaveText('Ready')
  await officialRow.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
  await expect(page.getByRole('menuitem', { name: /Repair plugin files/ })).toBeEnabled()
  await expect(page.getByRole('menuitem', { name: /Uninstall/ })).toHaveCount(0)
  await page.keyboard.press('Escape')
  const alternative = rows.filter({ hasText: 'example/plugins' })
  await expect(alternative).not.toContainText('1.0.0')
  await expect(alternative).toContainText('Will replace Official built-in')
  await expect(alternative.getByRole('button', { name: 'Actions for WorkBuddy' })).toBeEnabled()
  await expect(officialRow).not.toContainText('Will replace')

  await page.getByRole('tab', { name: 'Installed' }).click()
  await expect(rows).toHaveCount(1)
  await expect(officialRow).toBeVisible()
  await page.getByRole('button', { name: 'Filters', exact: true }).click()
  await page.getByRole('combobox', { name: /source/i }).click()
  await page.getByRole('option', { name: official.repository }).click()
  await page.getByRole('button', { name: /View results/ }).click()
  await expect(officialRow).toBeVisible()
  await officialRow.getByRole('button', { name: 'WorkBuddy', exact: true }).click()
  const detail = page.getByRole('dialog', { name: 'WorkBuddy' })
  await expect(detail).toContainText('Official built-in')
  await expect(detail.locator('dt:text-is("Installed on") + dd')).toHaveText('11/14/2023, 10:13:20 PM')
  await expect(detail.getByRole('button', { name: 'Install version' })).toBeEnabled()
  await detail.getByRole('button', { name: 'Close' }).click()
  await page.getByRole('tab', { name: /updates/i }).click()
  await expect(rows).toHaveCount(0)

  await page.setViewportSize({ width: 320, height: 700 })
  await page.getByRole('tab', { name: 'Installed' }).click()
  const mobileRows = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(mobileRows).toHaveCount(1)
  await expect(mobileRows).toContainText('Official built-in')
  await expect(mobileRows.getByRole('button', { name: 'Actions for WorkBuddy' })).toBeEnabled()
})

test('bundled plugins cannot be uninstalled and expose restore when overridden or missing', async ({ page }) => {
  const overridden: PluginSummary = { ...installed, version: '2.0.0', source: 'marketplace', builtin_version: '1.0.0' }
  const bundledPreview: PluginPreview = {
    ...preview,
    id: 'preview-restore',
    vendor_id: 'codex-legacy',
    name: 'Legacy Codex',
    previous_version: null,
    new_version: '0.8.1',
    target_source: 'builtin',
    origin: null,
  }
  await prepareApp(page)
  await page.route('**/api/v1/vendor-plugins', (route) => route.fulfill({ json: { data: [overridden] } }))
  await page.route('**/api/v1/plugin-marketplace', (route) =>
    route.fulfill({
      json: {
        data: {
          refreshing: false,
          auto_updates: [],
          pending_auto_updates: [],
          sources: [],
          entries: [],
          bundled: [
            { vendor_id: 'codex-legacy', name: 'Legacy Codex', version: '0.8.1', pending_update: bundledPreview },
          ],
          update_count: 0,
        },
      },
    }),
  )
  await page.route('**/api/v1/vendor-plugins/workbuddy/restore', (route) =>
    route.fulfill({
      json: {
        data: {
          ...preview,
          id: 'preview-wb-restore',
          previous_version: '2.0.0',
          new_version: '1.0.0',
          target_source: 'builtin',
          origin: null,
          is_downgrade: true,
        },
      },
    }),
  )

  await page.goto('/vendor-plugins')
  const workbuddyRow = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await workbuddyRow.getByRole('button', { name: 'WorkBuddy', exact: true }).click()
  const detail = page.getByRole('dialog', { name: 'WorkBuddy' })
  await expect(detail).toContainText('Bundled version')
  await expect(detail).toContainText('1.0.0')
  await expect(detail.getByRole('button', { name: 'Uninstall' })).toHaveCount(0)
  await detail.getByRole('button', { name: 'Restore built-in version' }).click()
  await expect(page.getByRole('dialog', { name: 'Review plugin change' })).toContainText('Downgrade')
  await page.getByRole('dialog', { name: 'Review plugin change' }).getByRole('button', { name: 'Cancel' }).click()
  await detail.getByRole('button', { name: 'Close' }).click()

  await page.getByRole('button', { name: /Official built-ins/ }).click()
  const missingRow = page.getByRole('listitem').filter({ hasText: 'Legacy Codex' })
  await expect(missingRow).toContainText('Awaiting confirmation')
  await missingRow.getByRole('button', { name: 'Review update' }).click()
  await expect(page.getByRole('dialog', { name: 'Review plugin change' })).toContainText('Legacy Codex')
})

test('reads cached marketplace on load without auto-refresh and keeps cached plugins on manual refresh failure', async ({
  page,
}) => {
  await mockMarketplace(page, [installed])
  let checks = 0
  let reads = 0
  const { promise: pending, resolve: finishRefresh } = Promise.withResolvers<void>()
  await page.route('**/api/v1/plugin-marketplace', (route) => {
    reads++
    return route.fulfill({ json: { data: view() } })
  })
  await page.route('**/api/v1/plugin-marketplace/refresh', async (route) => {
    checks++
    await pending
    return route.fulfill({ status: 500, json: { message: 'Refresh failed' } })
  })
  await page.goto('/vendor-plugins')
  await expect(page.getByText('WorkBuddy').first()).toBeVisible()
  expect(checks).toBe(0)
  await page.getByRole('button', { name: 'Check updates' }).click()
  await expect.poll(() => checks).toBe(1)
  finishRefresh()
  await expect.poll(() => reads).toBeGreaterThanOrEqual(2)
  await expect(page.getByText('WorkBuddy').first()).toBeVisible()
  await expect(page.getByRole('dialog')).toHaveCount(0)
})

test('download progress uses real byte counts and verification returns to indeterminate progress', async ({ page }) => {
  await mockMarketplace(page)
  await page.addInitScript(() => {
    const original = window.fetch.bind(window)
    window.fetch = (input, options) => {
      const url = input instanceof Request ? input.url : String(input)
      if (!url.endsWith('/plugin-marketplace/preview-install')) return original(input, options)
      const body = new ReadableStream({
        start(controller) {
          window.addEventListener('plugin-progress', (event) => {
            const value = (event as CustomEvent).detail
            controller.enqueue(new TextEncoder().encode(`event: progress\ndata: ${JSON.stringify(value)}\n\n`))
          })
          options?.signal?.addEventListener('abort', () => controller.close())
        },
      })
      return Promise.resolve(new Response(body, { headers: { 'content-type': 'text/event-stream' } }))
    }
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Install', exact: true }).click()
  const progress = page.locator('[data-sonner-toast]').getByRole('progressbar')
  await expect(progress).toHaveAttribute('aria-valuetext', /Preparing/)
  const emit = (detail: { stage: string; received?: number; total?: number }) =>
    page.evaluate((detail) => window.dispatchEvent(new CustomEvent('plugin-progress', { detail })), detail)
  await emit({ stage: 'download', received: 1024, total: 4096 })
  await expect(progress).toHaveAttribute('aria-valuenow', '25')
  await expect(progress).toHaveAttribute('aria-valuetext', /Downloading.*25%/)
  await expect(page.locator('[data-sonner-toast]')).toContainText('1 KiB / 4 KiB')
  await emit({ stage: 'verify' })
  await expect(progress).toHaveAttribute('aria-valuetext', /Verifying/)
  await expect(progress).not.toHaveAttribute('aria-valuenow')
  await page.getByRole('button', { name: 'Cancel' }).click()
  await expect(progress).toHaveCount(0)
})

test('preparation shows a cancellable bottom-right notification', async ({ page }) => {
  await mockMarketplace(page)
  const { promise: pending, resolve: releaseRequest } = Promise.withResolvers<void>()
  await page.route('**/api/v1/plugin-marketplace/preview-install', async (route) => {
    await pending
    await route
      .fulfill({ contentType: 'text/event-stream', body: `event: preview\ndata: ${JSON.stringify(preview)}\n\n` })
      .catch(() => {})
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Install', exact: true }).first().click()
  const notification = page.locator('[data-sonner-toast]').filter({ hasText: 'WorkBuddy' })
  await expect(notification).toContainText('Preparing')
  await expect
    .poll(async () => {
      const rect = await notification.getByRole('status').boundingBox()
      const viewport = page.viewportSize()!
      return (
        rect && [rect.width, viewport.width - rect.x - rect.width, Math.round(viewport.height - rect.y - rect.height)]
      )
    })
    .toEqual([344, 18, 18])
  await expect(page.locator('[data-sonner-toaster][data-y-position="bottom"][data-x-position="right"]')).toContainText(
    'WorkBuddy',
  )
  await notification.getByRole('button', { name: 'Cancel' }).click()
  releaseRequest()
  await expect(notification).toHaveCount(0)
  await expect(page.getByRole('dialog')).toHaveCount(0)
})

test('install prepares the selected release and requires confirmation', async ({ page }) => {
  await mockMarketplace(page)
  let prepared = false
  let confirmed = false
  const { promise: confirmPending, resolve: finishConfirm } = Promise.withResolvers<void>()
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) => {
    expect(route.request().postDataJSON()).toMatchObject({
      source_id: source.id,
      release_id: release.release_id,
      vendor_id: release.vendor_id,
      version: release.version,
      catalog_sha256: release.catalog_sha256,
    })
    prepared = true
    return route.fulfill({
      contentType: 'text/event-stream',
      body: `event: preview\ndata: ${JSON.stringify(preview)}\n\n`,
    })
  })
  await page.route('**/api/v1/vendor-plugins/confirm', async (route) => {
    expect(route.request().postDataJSON().preview_id).toBe(preview.id)
    confirmed = true
    await confirmPending
    return route.fulfill({ json: { data: { ...installed, version: '2.0.0' } } })
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Install', exact: true }).first().click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toContainText('WorkBuddy')
  expect(prepared).toBe(true)
  expect(confirmed).toBe(false)
  await dialog
    .getByRole('button', { name: /apply|install/i })
    .last()
    .click()
  await expect.poll(() => confirmed).toBe(true)
  const notification = page.locator('[data-sonner-toast]').filter({ hasText: 'WorkBuddy' })
  await expect(notification).toContainText('Applying')
  await expect(notification).not.toContainText('%')
  finishConfirm()
  await expect(notification).toContainText('Plugin installed and enabled.')
  await notification.getByRole('button', { name: 'Close' }).click()
  await expect(notification).toHaveCount(0)
})

test('bundled plugins recheck retired connections before reopening a blocked preview', async ({ page }) => {
  const current: PluginPreview = { ...preview, target_source: 'builtin', origin: null, retired_channel_providers: [] }
  const blocked = { ...current, retired_channel_providers: [{ id: 'removed', name: 'Removed account' }] }
  await prepareApp(page)
  await page.route('**/api/v1/vendor-plugins', (route) => route.fulfill({ json: { data: [] } }))
  await page.route('**/api/v1/plugin-marketplace', (route) =>
    route.fulfill({
      json: {
        data: {
          refreshing: false,
          auto_updates: [],
          pending_auto_updates: [],
          sources: [],
          entries: [],
          update_count: 0,
          bundled: [
            { vendor_id: current.vendor_id, name: current.name, version: current.new_version, pending_update: blocked },
          ],
        },
      },
    }),
  )
  let deleted = false
  await page.route('**/api/v1/vendor-plugins/*/restore', (route) =>
    route.fulfill({ json: { data: deleted ? current : blocked } }),
  )
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: /Official built-ins/ }).click()
  const review = page.getByRole('button', { name: 'Review update' })
  await review.click()
  const dialog = page.getByRole('dialog', { name: 'Review plugin change' })
  await expect(dialog).toContainText('Removed account')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  deleted = true
  await review.click()
  await expect(dialog).toBeVisible()
  await expect(dialog).not.toContainText('Removed account')
  await expect(dialog.getByRole('button', { name: /apply|install|update/i }).last()).toBeEnabled()
})

test('retired connections block updates until deletion and a new preview', async ({ page }) => {
  await mockMarketplace(page, [installed], true)
  const blocked = {
    ...preview,
    previous_version: installed.version,
    previous_origin: origin,
    affected_providers: [{ id: 'team-1', name: 'Team account' }],
    retired_channel_providers: [{ id: 'team-1', name: 'Team account' }],
    affected_bindings: [{ provider_id: 'team-1', route_id: 'shared', upstream_model: 'model-1', capability: 'infer' }],
  }
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) =>
    route.fulfill({ contentType: 'text/event-stream', body: `event: preview\ndata: ${JSON.stringify(blocked)}\n\n` }),
  )
  await page.goto('/vendor-plugins')
  await page.getByRole('tab', { name: /updates/i }).click()
  await page.getByRole('button', { name: 'Update', exact: true }).first().click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toContainText('Team account')
  await expect(dialog).toContainText('team-1')
  await expect(dialog).toContainText('If no enabled targets remain on an affected route')
  await expect(dialog).toContainText('the route and its disabled targets are also deleted')
  await expect(dialog).toContainText('If a platform feature uses that route, unbind it before deleting the connection')
  await expect(dialog).toContainText('shared')
  await expect(dialog).not.toContainText('You can continue without removing these settings')
  await expect(dialog.getByRole('button', { name: /apply|install|update/i }).last()).toBeDisabled()
})

test('an update opens a review and is never applied before confirmation', async ({ page }) => {
  await mockMarketplace(page, [installed], true)
  let confirmed = false
  await page.route('**/api/v1/plugin-marketplace/preview-install', async (route) => {
    expect(route.request().postDataJSON()).toMatchObject({
      source_id: 'community',
      vendor_id: 'workbuddy',
      version: '2.0.0',
    })
    await route.fulfill({
      contentType: 'text/event-stream',
      body: `event: preview\ndata: ${JSON.stringify({ ...preview, previous_version: '1.0.0', previous_origin: origin })}\n\n`,
    })
  })
  await page.route('**/api/v1/vendor-plugins/confirm', async (route) => {
    expect(route.request().postDataJSON().preview_id).toBe(preview.id)
    confirmed = true
    await route.fulfill({ json: { data: { ...installed, version: '2.0.0' } } })
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('tab', { name: /updates/i }).click()
  await page.getByRole('button', { name: 'Update', exact: true }).first().click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toBeVisible()
  await expect(dialog).toContainText('WorkBuddy')
  expect(confirmed).toBe(false)
  await dialog.getByRole('button', { name: /cancel/i }).click()
  expect(confirmed).toBe(false)
  await page.getByRole('button', { name: 'Update', exact: true }).first().click()
  await page
    .getByRole('dialog')
    .getByRole('button', { name: /apply|install|update/i })
    .last()
    .click()
  await expect.poll(() => confirmed).toBe(true)
})

test('adding a source requires reviewing its fingerprint before trust', async ({ page }) => {
  await mockMarketplace(page)
  let added = false
  await page.route('**/api/v1/plugin-sources', (route) => {
    if (route.request().method() === 'POST') {
      expect(route.request().postDataJSON()).toEqual({ preview_id: 'source-preview' })
      added = true
      return route.fulfill({ json: { data: source } })
    }
    return route.fulfill({ json: { data: [] } })
  })
  await page.route('**/api/v1/plugin-sources/preview', (route) => {
    expect(route.request().postDataJSON()).toMatchObject({ url: source.url })
    return route.fulfill({
      json: {
        data: {
          id: 'source-preview',
          preview_id: 'source-preview',
          repository_id: source.repository_id,
          repository: source.repository,
          url: source.url,
          public_key: source.public_key,
          fingerprint: source.fingerprint,
          mirrored: false,
          releases: [release],
        },
      },
    })
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Plugin sources' }).click()
  await page.getByRole('button', { name: 'Add source' }).click()
  await page.getByLabel('GitHub repository URL').fill(source.url)
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(page.getByLabel('GitHub repository URL')).toHaveValue(source.url)
  await page.getByRole('button', { name: 'Preview source' }).click()
  await expect(page.getByText(source.fingerprint).first()).toBeVisible()
  await expect(page.getByText('WorkBuddy').last()).toBeVisible()
  expect(added).toBe(false)
  await page.getByRole('button', { name: 'Trust and add' }).click()
  await expect.poll(() => added).toBe(true)
})

test('marketplace controls are available in Chinese', async ({ page }) => {
  await mockMarketplace(page)
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.goto('/vendor-plugins')
  await expect(page.getByRole('heading', { name: '供应商插件' })).toBeVisible()
  await expect(page.getByRole('tab', { name: '已安装' })).toBeVisible()
  const search = page.getByRole('searchbox', { name: /搜索插件/ }).or(page.getByPlaceholder(/搜索插件/))
  await search.fill('workbuddy')
  await expect(page.getByText('WorkBuddy').first()).toBeVisible()
})

test('marketplace remains usable at 320px with keyboard navigation', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 700 })
  await mockMarketplace(page)
  await page.goto('/vendor-plugins')
  await expect(page.getByRole('button', { name: 'Install', exact: true })).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
  const search = page.getByRole('searchbox', { name: /search plugins/i }).or(page.getByPlaceholder(/search plugins/i))
  await search.focus()
  await page.keyboard.type('workbuddy')
  const details = page.getByRole('button', { name: 'WorkBuddy', exact: true })
  await details.focus()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('dialog').getByRole('heading', { name: 'WorkBuddy', exact: true })).toBeVisible()
  await page.getByRole('dialog').getByRole('button', { name: 'Close', exact: true }).focus()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('dialog')).not.toBeVisible()
})

test('polls marketplace while background refresh is in flight and shows last-checked time once settled', async ({
  page,
}) => {
  await page.clock.install()
  await mockMarketplace(page, [installed])
  let refreshing = true
  let reads = 0
  await page.route('**/api/v1/plugin-marketplace', (route) => {
    reads++
    return route.fulfill({
      json: {
        data: {
          ...view(),
          refreshing,
          sources: [{ ...source, refreshing, succeeded_at: refreshing ? null : 1_788_350_400 }],
        },
      },
    })
  })
  await page.goto('/vendor-plugins')
  const checkButton = page.getByRole('button', { name: 'Check updates' })
  await expect(checkButton).toBeDisabled()
  await expect(checkButton).toHaveAttribute('aria-busy', 'true')
  await expect(page.getByText('Not checked yet')).toBeVisible()

  refreshing = false
  await page.clock.fastForward(2_100)
  await expect.poll(() => reads).toBeGreaterThanOrEqual(2)
  await expect(checkButton).toBeEnabled()
  await expect(page.getByText(/^Checked /)).toHaveAttribute('title', /2026/)
})

for (const kind of ['local', 'marketplace'] as const) {
  test(`uninstall ${kind} requires confirmation and refreshes the installed list`, async ({ page }) => {
    const plugins = [{ ...installed, source: kind, origin: kind === 'local' ? null : origin }]
    await mockMarketplace(page, plugins)
    await page.route('**/api/v1/vendor-plugins/workbuddy', (route) => {
      expect(route.request().method()).toBe('DELETE')
      plugins.pop()
      return route.fulfill({ json: { data: null } })
    })
    await page.goto('/vendor-plugins?tab=installed')
    await page.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
    await page.getByRole('menuitem', { name: /Uninstall plugin/ }).click()
    const dialog = page.getByRole('alertdialog')
    await expect(dialog).toContainText('Saved data will be retained')
    expect(plugins).toHaveLength(1)
    await dialog.getByRole('button', { name: 'Uninstall plugin' }).click()
    await expect(dialog).toHaveCount(0)
    await expect(page.locator('[data-resource-row]')).toHaveCount(0)
    expect(plugins).toHaveLength(0)
  })
}

test('repair all previews built-ins in order and stops on cancel', async ({ page }) => {
  const plugins = ['base', 'second', 'third'].map((vendor_id) => ({
    ...installed,
    vendor_id,
    name: vendor_id,
    source: 'builtin' as const,
    origin: null,
    builtin_version: installed.version,
  }))
  await mockMarketplace(page, plugins)
  const restored: string[] = []
  await page.route('**/api/v1/vendor-plugins/*/restore', (route) => {
    const id = route.request().url().split('/').at(-2)!
    restored.push(id)
    return route.fulfill({
      json: { data: { ...preview, id, name: id, vendor_id: id, target_source: 'builtin', origin: null } },
    })
  })
  await page.route('**/api/v1/vendor-plugins/confirm', (route) => route.fulfill({ json: { data: plugins[0] } }))
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Repair all' }).click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toContainText('base')
  await dialog
    .getByRole('button', { name: /apply|install|update/i })
    .last()
    .click()
  await expect(dialog).toContainText('second')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await expect(dialog).toHaveCount(0)
  expect(restored).toEqual(['base', 'second'])
})

test('failed download retains the installed version and retry returns to review', async ({ page }) => {
  await mockMarketplace(page, [installed], true)
  let attempts = 0
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) => {
    if (!attempts++) return route.fulfill({ status: 503, json: { message: 'Unavailable' } })
    return route.fulfill({
      contentType: 'text/event-stream',
      body: `event: preview\ndata: ${JSON.stringify(preview)}\n\n`,
    })
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Update', exact: true }).click()
  const toast = page.locator('[data-sonner-toast]')
  await expect(toast).toContainText('Kept version 1.0.0')
  await expect(toast.getByRole('progressbar')).toHaveCount(0)
  await toast.getByRole('button', { name: 'Retry' }).click()
  await expect(page.getByRole('dialog')).toContainText('WorkBuddy')
  expect(attempts).toBe(2)
})

test('resetting a repository filter also clears the previous all-sources selection', async ({ page }) => {
  await twoSources(page)
  await page.getByRole('button', { name: 'Filters', exact: true }).click()
  await page.getByRole('button', { name: 'Official source 1' }).click()
  await page.getByRole('combobox', { name: 'All sources' }).click()
  await page.getByRole('option', { name: source.repository }).click()
  await page.getByRole('button', { name: 'Reset filters' }).click()
  await page.getByRole('button', { name: 'View results (2)' }).click()
  await expect(page.locator('[data-resource-row]')).toHaveCount(2)
})

const bundledBase: PluginSummary = {
  ...installed,
  vendor_id: 'base',
  name: 'Base',
  source: 'builtin',
  origin: null,
  builtin_version: installed.version,
}

test('a rejected local import dismisses the previous failed download retry', async ({ page }) => {
  await mockMarketplace(page, [installed], true)
  await page.route('**/api/v1/plugin-marketplace/preview-install', (route) =>
    route.fulfill({ status: 503, json: { message: 'Unavailable' } }),
  )
  await page.route('**/api/v1/vendor-plugins/import', (route) =>
    route.fulfill({ status: 400, json: { message: 'Invalid file' } }),
  )
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Update', exact: true }).click()
  const retry = page.locator('[data-sonner-toast]').getByRole('button', { name: 'Retry' })
  await expect(retry).toBeVisible()
  await page
    .locator('#vendor-plugin-file')
    .setInputFiles({ name: 'invalid.wasm', mimeType: 'application/wasm', buffer: Buffer.from('invalid') })
  await expect(page.getByRole('alert')).toContainText('invalid.wasm')
  await expect(retry).toHaveCount(0)

  await page.getByRole('button', { name: 'Update', exact: true }).click()
  await expect(retry).toBeVisible()
  await page.locator('#vendor-plugin-file').evaluate((input: HTMLInputElement) => {
    const files = new DataTransfer()
    const chunk = new Blob([new Uint8Array(1024 * 1024)])
    files.items.add(new File(Array<Blob>(65).fill(chunk), 'oversized.wasm'))
    input.files = files.files
    input.dispatchEvent(new Event('change', { bubbles: true }))
  })
  await expect(page.getByRole('alert')).toContainText('oversized.wasm')
  await expect(retry).toHaveCount(0)
})

test('repair all keeps progress and cancellation when switching to an empty Updates tab', async ({ page }) => {
  const second = { ...bundledBase, vendor_id: 'second', name: 'Second plugin' }
  await mockMarketplace(page, [bundledBase, second])
  const firstReady = Promise.withResolvers<void>()
  const secondReady = Promise.withResolvers<void>()
  await page.route('**/api/v1/vendor-plugins/*/restore', async (route) => {
    const plugin = route.request().url().endsWith('/base/restore') ? bundledBase : second
    await (plugin === bundledBase ? firstReady : secondReady).promise
    await route.fulfill({
      json: {
        data: { ...preview, vendor_id: plugin.vendor_id, name: plugin.name, target_source: 'builtin', origin: null },
      },
    })
  })
  await page.route('**/api/v1/vendor-plugins/confirm', (route) => route.fulfill({ json: { data: bundledBase } }))
  await page.goto('/vendor-plugins')
  const repair = page.getByRole('button', { name: 'Repair all' })
  await repair.click()
  const progress = page.locator('[data-sonner-toast]')
  await expect(progress.filter({ hasText: bundledBase.name })).toBeVisible()
  await page.getByRole('tab', { name: 'Updates 0' }).click()
  await expect(repair).toHaveCount(0)
  firstReady.resolve()
  await page.getByRole('dialog').getByRole('button', { name: 'Apply plugin change' }).click()
  const next = progress.filter({ hasText: second.name })
  await expect(next.getByRole('progressbar')).toBeVisible()
  await next.getByRole('button', { name: 'Cancel' }).click()
  const response = page.waitForResponse('**/api/v1/vendor-plugins/second/restore')
  secondReady.resolve()
  await (await response).finished()
  await page.getByRole('tab', { name: 'All', exact: true }).click()
  await expect(repair).toBeEnabled()
  await expect(page.getByRole('dialog')).toHaveCount(0)
})

test('repair locks other actions and a late cancelled restore cannot replace the next preview', async ({ page }) => {
  const pending = {
    ...preview,
    id: 'pending',
    name: 'Pending',
    vendor_id: 'pending',
    target_source: 'builtin' as const,
    origin: null,
  }
  await mockMarketplace(page, [
    bundledBase,
    installed,
    { ...bundledBase, vendor_id: 'pending', name: 'Pending', pending_update: pending },
  ])
  const { promise: blocked, resolve: releaseRestore } = Promise.withResolvers<void>()
  await page.route('**/api/v1/vendor-plugins/base/restore', async (route) => {
    await blocked
    await route.fulfill({ json: { data: { ...pending, id: 'late', vendor_id: 'base', name: 'Late restore' } } })
  })
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: /Official built-ins/ }).click()
  await page.getByRole('button', { name: 'Repair all' }).click()
  const review = page.getByRole('button', { name: 'Review update' })
  await expect(review).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Pending', exact: true })).toBeDisabled()
  await page.getByRole('button', { name: 'Actions for WorkBuddy' }).click()
  await expect(page.getByRole('menuitem', { name: /Uninstall plugin/ })).toHaveAttribute('aria-disabled', 'true')
  await page.keyboard.press('Escape')
  await page.locator('[data-sonner-toast]').getByRole('button', { name: 'Cancel' }).click()
  await review.click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toContainText('Pending')
  const response = page.waitForResponse('**/api/v1/vendor-plugins/base/restore')
  releaseRestore()
  await (await response).finished()
  await page.evaluate(async () => {
    const frame = Promise.withResolvers<void>()
    requestAnimationFrame(() => requestAnimationFrame(() => frame.resolve()))
    await frame.promise
  })
  await expect(dialog).toContainText('Pending')
  await expect(dialog).not.toContainText('Late restore')
})

test('a failed repair remains visible after an earlier refresh error', async ({ page }) => {
  await mockMarketplace(page, [bundledBase])
  await page.route('**/api/v1/plugin-marketplace/refresh', (route) =>
    route.fulfill({ status: 500, json: { message: 'Refresh failed' } }),
  )
  await page.route('**/api/v1/vendor-plugins/base/restore', (route) =>
    route.fulfill({ status: 503, json: { message: 'Restore failed' } }),
  )
  await page.goto('/vendor-plugins')
  await page.getByRole('button', { name: 'Check updates' }).click()
  await expect(page.getByRole('alert')).toBeVisible()
  await page.getByRole('button', { name: 'Repair all' }).click()
  const restoreAlert = page.getByRole('alert').filter({ hasText: 'Could not prepare the restore. Try again.' })
  await expect(restoreAlert).toContainText('Request failed')
  await expect(restoreAlert).not.toContainText('Restore failed')
})

test('retrying a failed first file generates a new preview before continuing the import queue', async ({ page }) => {
  await mockMarketplace(page)
  const confirmations: string[] = []
  const files: string[] = []
  await page.route('**/api/v1/vendor-plugins/import', (route) => {
    const file = route.request().postDataBuffer()!.toString().includes('first') ? 'first' : 'second'
    files.push(file)
    return route.fulfill({
      json: {
        data: {
          ...preview,
          id: `${file}-${files.length}`,
          name: `File ${file}`,
          vendor_id: file,
          origin: null,
          target_source: 'local',
        },
      },
    })
  })
  await page.route('**/api/v1/vendor-plugins/confirm', (route) => {
    confirmations.push(route.request().postDataJSON().preview_id)
    if (confirmations.length === 1)
      return route.fulfill({ status: 503, json: { message: 'Commit failed', commit_state: 'none' } })
    return route.fulfill({ json: { data: installed } })
  })
  await page.goto('/vendor-plugins')
  await page
    .locator('#vendor-plugin-file')
    .setInputFiles(
      ['first', 'second'].map((name) => ({
        name: `${name}.wasm`,
        mimeType: 'application/wasm',
        buffer: Buffer.from(name),
      })),
    )
  const dialog = page.getByRole('dialog')
  const apply = dialog.getByRole('button', { name: 'Apply plugin change' })
  await expect(dialog).toContainText('File first')
  await apply.click()
  await dialog.getByRole('button', { name: 'Retry' }).click()
  await expect(dialog).toContainText('File first')
  await apply.click()
  await expect(dialog).toContainText('File second')
  await apply.click()
  await expect(dialog).toHaveCount(0)
  expect(files).toEqual(['first', 'first', 'second'])
  expect(confirmations).toEqual(['first-1', 'first-2', 'second-3'])
})
