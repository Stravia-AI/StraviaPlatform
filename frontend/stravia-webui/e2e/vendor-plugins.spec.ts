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
    auto_updates: [],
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
  await expect(dialog.getByRole('alert')).toContainText('HTTP 503')
  await expect(toggle).toBeEnabled()
  await expect(toggle).not.toBeChecked()
  fail = false
  await toggle.click()
  await expect(toggle).toBeChecked()
  await expect(dialog.getByRole('alert')).toHaveCount(0)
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
  await expect(row).toContainText('Up to date')
  await expect(row).not.toContainText('Preparing automatic update')
  await expect(page.locator('[data-sonner-toast]')).toHaveCount(0)
})

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`automatic-update switch is labeled and operable in ${locale}`, async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 900 })
    await mockMarketplace(page)
    await mockSourceSwitch(page)
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    await page.goto('/vendor-plugins')
    await page.getByRole('button', { name: locale === 'en-US' ? 'Plugin sources' : '插件源' }).click()
    const dialog = page.getByRole('dialog')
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
      await expect(row).not.toContainText(locale === 'en-US' ? 'Up to date' : '已是最新')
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
  await expect(row.getByRole('button', { name: 'Reinstall from source', exact: true })).toBeEnabled()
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
  await page.getByRole('combobox', { name: /source/i }).click()
  await page.getByRole('option', { name: /example\/plugins/i }).click()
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
  const current = rows.filter({ hasText: 'Current source' })
  await expect(current.getByRole('button', { name: 'Update', exact: true })).toBeEnabled()
  await expect(current.getByLabel('Current version')).toHaveText('1.0.0')
  await expect(current.getByLabel('Candidate version')).toHaveText('2.0.0')
  const candidate = rows.filter({ hasText: official.repository })
  await expect(candidate).toContainText('Will replace example/plugins')
  await expect(candidate).not.toContainText('1.0.0')
  await expect(candidate.getByLabel('Candidate version')).toHaveText('2.0.0')
  await expect(candidate.getByRole('button', { name: 'Replace source' })).toBeEnabled()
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
  await expect(rows).toContainText('Current source')
  await page.getByRole('combobox', { name: 'All sources' }).click()
  await page.getByRole('option', { name: official.repository }).click()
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
  const replace = row.getByRole('button', { name: 'Replace source' })
  await expect(impact).toBeVisible()
  const bounds = await impact.boundingBox()
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(320)
  expect(bounds!.y + bounds!.height).toBeLessThanOrEqual((await replace.boundingBox())!.y)
  await replace.press('Enter')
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
  await page.getByRole('combobox', { name: /source/i }).click()
  await page.getByRole('option', { name: source.repository }).click()
  const candidate = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(candidate).toContainText('Will replace Local')
  await expect(candidate.getByRole('button', { name: 'Replace source' })).toBeEnabled()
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
  await expect(row).toContainText(official.repository)
  await expect(row.getByText('Local', { exact: true })).toBeVisible()
  await expect(row.getByText('Installed', { exact: true })).toBeVisible()
  await expect(row.getByText(local.version, { exact: true })).toHaveCount(1)
  await expect(row).not.toContainText('Current source')
  await page.getByRole('tab', { name: /updates/i }).click()
  await expect(row).toHaveCount(0)
  await page.getByRole('tab', { name: 'Installed' }).click()
  await page.getByPlaceholder(/Search plugins/).fill('local')
  await page.setViewportSize({ width: 320, height: 700 })
  await row.getByText('Local', { exact: true }).click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toContainText('Local file; publisher not verified.')
  await dialog.getByRole('button', { name: 'Close' }).click()
  await row.getByRole('button', { name: 'Replace source' }).click()
  await expect(dialog).toContainText(official.repository)
  await expect(dialog).toContainText('Local')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await expect(row.getByText('Local', { exact: true })).toBeVisible()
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
  const rows = page.getByRole('list', { name: '供应商插件' }).getByRole('listitem')
  await expect(rows).toHaveCount(3)
  await page.evaluate(() => document.fonts.ready)
  for (const width of [1440, 640, 320]) {
    await page.setViewportSize({ width, height: 900 })
    const positions = await rows
      .getByRole('status')
      .or(rows.getByLabel('当前版本'))
      .evaluateAll((cells) => cells.map((cell) => cell.getBoundingClientRect().x))
    expect(positions).toHaveLength(6)
    expect(new Set(positions).size).toBe(1)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  }
  await expect(rows.getByText('有新版，需先升级 Stravia')).toHaveCount(2)
  await expect(rows.filter({ hasText: base.name }).getByRole('status')).toHaveText('已安装')
  await page.getByRole('tab', { name: '有更新 2' }).click()
  await expect(rows).toHaveCount(2)
  await expect(rows.getByRole('button', { name: '从来源重新安装' })).toBeEnabled()
  await expect(rows.getByRole('button', { name: '替换来源' })).toBeEnabled()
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
  await expect(rows).toHaveCount(2)
  const officialRow = rows.filter({ hasText: 'Official' })
  await expect(officialRow).toContainText('Bundled')
  await expect(officialRow.getByLabel('Current version')).toHaveText('1.0.0')
  await expect(officialRow).toContainText('2.0.0')
  await expect(officialRow.getByText('Installed', { exact: true })).toBeVisible()
  await expect(officialRow.getByRole('button', { name: 'Reinstall from source' })).toBeEnabled()
  const alternative = rows.filter({ hasText: 'example/plugins' })
  await expect(alternative).not.toContainText('1.0.0')
  await expect(alternative).toContainText('Will replace Bundled')
  await expect(alternative.getByRole('button', { name: 'Replace source' })).toBeEnabled()
  await expect(officialRow).not.toContainText('Will replace')

  await page.getByRole('tab', { name: 'Installed' }).click()
  await expect(rows).toHaveCount(1)
  await expect(officialRow).toBeVisible()
  await page.getByRole('combobox', { name: /source/i }).click()
  await page.getByRole('option', { name: official.repository }).click()
  await expect(officialRow).toBeVisible()
  await officialRow.getByRole('button', { name: 'WorkBuddy' }).click()
  const detail = page.getByRole('dialog', { name: 'WorkBuddy' })
  await expect(detail).toContainText('Bundled')
  await expect(detail.locator('dt:text-is("Installed on") + dd')).toHaveText('11/14/2023, 10:13:20 PM')
  await expect(detail.getByRole('button', { name: 'Install version' })).toBeEnabled()
  await detail.getByRole('button', { name: 'Close' }).click()
  await page.getByRole('tab', { name: /updates/i }).click()
  await expect(rows).toHaveCount(0)

  await page.setViewportSize({ width: 320, height: 700 })
  await page.getByRole('tab', { name: 'Installed' }).click()
  const mobileRows = page.getByRole('listitem').filter({ hasText: 'WorkBuddy' })
  await expect(mobileRows).toHaveCount(1)
  await expect(mobileRows).toContainText('Bundled')
  await expect(mobileRows).toContainText('Official')
  await expect(mobileRows.getByRole('button', { name: 'Reinstall from source' })).toBeEnabled()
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
          auto_updates: [],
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
  await workbuddyRow.getByRole('button', { name: 'WorkBuddy' }).click()
  const detail = page.getByRole('dialog', { name: 'WorkBuddy' })
  await expect(detail).toContainText('Bundled version')
  await expect(detail).toContainText('1.0.0')
  await expect(detail.getByRole('button', { name: 'Uninstall' })).toHaveCount(0)
  await detail.getByRole('button', { name: 'Restore bundled version' }).click()
  await expect(page.getByRole('dialog', { name: 'Review plugin change' })).toContainText('Downgrade')
  await page.getByRole('dialog', { name: 'Review plugin change' }).getByRole('button', { name: 'Cancel' }).click()
  await detail.getByRole('button', { name: 'Close' }).click()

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
          auto_updates: [],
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
  await expect(page.getByText(/^Checked /)).toBeVisible()
})
