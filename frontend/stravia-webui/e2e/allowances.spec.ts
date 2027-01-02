import { routePage } from './prepare-app'
import { expect, test, type Page } from '@playwright/test'

import { prepareApp } from './prepare-app'

interface AllowanceFixture {
  provider_id: string
  [key: string]: unknown
}

const freshSnapshot = {
  guard_supported: true,
  missing_guarded_keys: [],
  suspension: null,
  provider_id: 'provider-alpha',
  provider_name: 'Alpha account',
  catalog_provider_id: 'openai-codex',
  channel: 'codex',
  plan_label: 'Pro',
  account_label: 'alpha@example.test',
  status: 'fresh',
  fetched_at: '2026-09-01T12:00:00Z',
  allowances: [
    {
      key: 'weekly',
      guarded: false,
      label: 'Weekly',
      kind: 'quota_window',
      used: { value: 55.625, unit: 'tokens' },
      remaining: { value: 44.375, unit: 'tokens' },
      limit: { value: 100, unit: 'tokens' },
      used_percent: 55.625,
      reset_at: 1788883200000,
      condition: 'normal',
      forecast: { status: 'no_risk', projected_remaining_percent: 24.5 },
    },
    {
      key: 'credits_balance',
      guarded: false,
      label: 'Credit balance',
      kind: 'balance',
      remaining: { value: 0, unit: 'currency', currency: 'USD' },
      forecast: { status: 'will_exhaust' },
    },
    {
      key: 'credits_balance_cny',
      guarded: false,
      label: 'Credit balance',
      kind: 'balance',
      remaining: { value: 9.989, unit: 'currency', currency: 'CNY' },
      condition: 'normal',
      forecast: { status: 'unknown' },
    },
  ],
  models: [
    {
      model: 'gpt-5.3-codex-spark',
      allowances: [
        {
          key: 'weekly_model',
          guarded: false,
          label: 'Weekly',
          kind: 'quota_window',
          remaining: { value: 25, unit: 'tokens' },
          reset_at: 1788282000000,
          condition: 'tight',
          forecast: { status: 'will_exhaust', exhausts_at: 1788200000000 },
        },
      ],
    },
  ],
}

const staleSnapshot = {
  guard_supported: true,
  missing_guarded_keys: [],
  suspension: null,
  provider_id: 'provider-beta',
  provider_name: 'Beta account',
  catalog_provider_id: 'openai',
  channel: 'codex',
  status: 'stale',
  fetched_at: '2026-09-01T11:30:00Z',
  allowances: [
    {
      key: 'weekly',
      guarded: false,
      label: 'Weekly',
      kind: 'quota_window',
      used_percent: 111.25,
      used: { value: 111.25, unit: 'requests' },
      limit: { value: 100, unit: 'requests' },
      reset_at: 1788796800000,
      condition: 'exhausted',
      forecast: { status: 'will_exhaust', projected_remaining_percent: 0, exhausts_at: 1788700000000 },
    },
  ],
  models: [],
  error: { category: 'rate_limited', message: 'safe backend message' },
}

const currentOutage = { ...staleSnapshot, status: 'fresh', error: undefined }

const errorSnapshot = {
  guard_supported: false,
  missing_guarded_keys: [],
  suspension: null,
  provider_id: 'provider-gamma',
  provider_name: 'Gamma account',
  catalog_provider_id: 'github-copilot',
  channel: 'default',
  status: 'error',
  allowances: [],
  models: [],
  error: { category: 'authentication', message: 'safe backend message' },
}

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
})

async function mockProviders(page: Page, snapshots: AllowanceFixture[]) {
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: {
        data: routePage(
          snapshots.map((snapshot) => ({
            id: snapshot.provider_id,
            name: snapshot.provider_name,
            vendor: snapshot.catalog_provider_id,
            channel: snapshot.channel,
            protocol: snapshot.channel === 'business' ? 'google-gemini' : 'open-responses',
            base_url: 'https://fixture.invalid',
            is_enabled: true,
            configured_credential_fields: [],
            proxy_mode: 'none',
            created_at: '',
            updated_at: '',
          })),
        ),
      },
    }),
  )
}

async function openAllowance(page: Page, id = 'provider-alpha', name = 'Alpha account allowance details') {
  const link = page.getByTestId(`allowance-provider-${id}`).getByRole('link', { name, exact: true })
  const url = `/admin/providers/${encodeURIComponent(id)}?view=allowance`
  await expect(link).toHaveAttribute('href', url)
  await link.click()
  await expect(page).toHaveURL(url)
  const details = page.getByRole('main')
  await expect(details.getByRole('heading', { name: /^(Allowance details|额度明细)$/ })).toBeVisible()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  return details
}

async function mockAllowances(page: Page, snapshots: AllowanceFixture[]) {
  await mockProviders(page, snapshots)
  const posts: string[] = []
  await page.route('**/api/v1/provider-allowances**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname
    if (request.method() === 'POST') posts.push(path)
    const providerId = path.match(/provider-allowances\/([^/]+?)(?:\/refresh)?$/)?.[1]
    if (providerId) {
      await route.fulfill({ json: { data: snapshots.find((snapshot) => snapshot.provider_id === providerId) ?? null } })
      return
    }
    await route.fulfill({
      json: {
        data: routePage(
          snapshots.map((snapshot) => ({
            provider_id: snapshot.provider_id,
            guard_supported: snapshot.guard_supported,
            suspension: snapshot.suspension,
            provider_name: snapshot.provider_name,
            catalog_provider_id: snapshot.catalog_provider_id,
            channel: snapshot.channel,
            snapshot,
            refreshing: false,
          })),
        ),
      },
    })
  })
  return posts
}

function teamQuota() {
  const window = { kind: 'quota_window', guarded: false, forecast: { status: 'unknown' } }
  return {
    ...freshSnapshot,
    provider_id: 'team',
    provider_name: 'Design team',
    catalog_provider_id: 'antigravity',
    channel: 'business',
    plan_label: 'Teams Premium',
    account_label: 'member@example.invalid',
    models: [],
    allowances: [
      {
        ...window,
        key: 'bucket:shared',
        label:
          'Shared pool / Five Hour Limit Remaining (5h) · Organization usage · All team members · ' +
          'LongDescription'.repeat(12),
        used_percent: 37.5,
        reset_at: NOW + 3600_000,
        window_seconds: 18000,
        condition: 'normal',
      },
      {
        ...window,
        key: 'bucket:week',
        label: 'Shared pool / Weekly (weekly)',
        used_percent: 100,
        reset_at: NOW + 86400_000,
        window_seconds: 604800,
        condition: 'exhausted',
      },
      { ...window, key: 'bucket:count', label: 'Shared pool / Count', remaining: { value: 124, unit: 'unknown' } },
      { ...window, key: 'bucket:empty', label: 'Shared pool / Missing' },
      { ...window, key: 'bucket:off', label: 'Shared pool / Unavailable (disabled)' },
    ],
  }
}

for (const locale of ['en-US', 'zh-CN'] as const) {
  test(`Team allowance shows shared windows across list, detail and overview (${locale})`, async ({ page }) => {
    const zh = locale === 'zh-CN'
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    await page.setViewportSize({ width: zh ? 375 : 1600, height: 960 })
    await page.clock.setFixedTime(NOW)
    const team = teamQuota()
    const posts = await mockAllowances(page, [team])
    await page.goto('/admin/providers')
    const link = page.getByRole('link', { name: /Design team (allowance details|额度详情)/ })
    await expect(link).toContainText('0%')
    await expect(link).toContainText('Weekly')
    await link.click()
    const details = page.getByRole('region', { name: /^(Allowance details|额度明细)$/ })
    await expect(details.getByText('Teams Premium')).toBeVisible()
    await expect(details.getByText('member@example.invalid')).toBeVisible()
    await expect(details.getByText(team.allowances[0].label, { exact: true })).toBeVisible()
    await expect(details.getByText(/62\.5%/)).toBeVisible()
    await expect(details.getByText(/37\.5%/)).toBeVisible()
    await expect(details.getByText(zh ? '剩余 124' : 'Remaining 124', { exact: true })).toBeVisible()
    await expect(details.getByText(zh ? '暂无数据' : 'No data', { exact: true })).toBeVisible()
    await expect(details.getByText(zh ? '已禁用' : 'Disabled', { exact: true })).toBeVisible()
    await expect(details.getByRole('button', { name: zh ? '1 小时后重置' : 'Resets in 1h', exact: true })).toBeVisible()
    await expect(details.getByRole('progressbar')).toHaveCount(2)
    await expect(details).not.toContainText(/tokens|credits|unknown|USD/)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
    await page.goto('/admin/allowances')
    const card = page.getByTestId('allowance-provider-team')
    await expect(card.getByText('62.5%', { exact: true })).toBeVisible()
    await expect(card.getByText('0%', { exact: true })).toBeVisible()
    await expect(card.getByText('124', { exact: true })).toBeVisible()
    await expect(card.getByText(team.allowances[0].label, { exact: true })).toBeVisible()
    await expect(card.getByText(zh ? '已禁用 1 项' : 'Disabled: 1')).toBeVisible()
    expect(await card.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBe(true)
    await page.getByRole('tab', { name: zh ? '已用' : 'Used', exact: true }).click()
    await expect(card.getByText('37.5%', { exact: true })).toBeVisible()
    await expect(card.getByText('100%', { exact: true })).toBeVisible()
    await expect(card.getByText('124', { exact: true })).toHaveCount(0)
    expect(posts).toEqual([])
  })

  test(`Team allowance explains hidden, absent, denied and stale readings on refresh (${locale})`, async ({ page }) => {
    const zh = locale === 'zh-CN'
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    await page.setViewportSize({ width: 1600, height: 1000 })
    await page.clock.setFixedTime(NOW)
    const team = teamQuota()
    const failed = (category: string, cached = false) => ({
      ...team,
      status: cached ? 'stale' : 'error',
      account_label: cached ? team.account_label : undefined,
      plan_label: cached ? team.plan_label : undefined,
      allowances: cached ? team.allowances : [],
      fetched_at: cached ? team.fetched_at : undefined,
      error: { category, message: 'RAW_UPSTREAM_SENTINEL' },
    })
    const snapshots: AllowanceFixture[] = [failed('visibility_disabled')]
    const posts = await mockAllowances(page, snapshots)
    const hidden = zh ? '上游未开放额度显示' : 'Quota visibility is not enabled upstream'
    const noData = zh ? '上游未返回可展示的额度数据' : 'Upstream returned no displayable quota data'
    const cached = zh ? '当前显示上次成功获取的缓存额度' : 'Showing cached quota from the last successful fetch'
    await page.goto('/admin/providers')
    const link = page.getByRole('link', { name: /Design team (allowance details|额度详情)/ })
    await expect(link).toContainText(hidden)
    await link.click()
    const details = page.getByRole('region', { name: /^(Allowance details|额度明细)$/ })
    await expect(details).toContainText(hidden)
    await expect(details.getByRole('status').filter({ hasText: zh ? '查询失败' : 'Check failed' })).toHaveAttribute(
      'data-tone',
      'error',
    )
    const refresh = details.getByRole('button', { name: zh ? '刷新' : 'Refresh', exact: true })
    for (const [category, reason] of [
      ['no_data', noData],
      ['permission_denied', zh ? '上游拒绝了本次额度查询' : 'Upstream denied this allowance check'],
      [
        'invalid_response',
        zh ? '额度服务返回了暂不支持的响应' : 'The allowance service returned an unsupported response',
      ],
      ['upstream_unavailable', zh ? '额度服务暂不可用' : 'The allowance service is unavailable'],
    ] as const) {
      snapshots[0] = failed(category)
      await refresh.click()
      await expect(details).toContainText(reason)
      await expect(details).not.toContainText(/0%|RAW_UPSTREAM_SENTINEL|Reconnect this provider|请重新连接/)
      await expect(details.getByRole('progressbar')).toHaveCount(0)
    }
    snapshots[0] = team
    await refresh.click()
    await expect(details.getByRole('progressbar')).toHaveCount(2)
    snapshots[0] = failed('no_data', true)
    await refresh.click()
    await expect(details).toContainText(cached)
    await expect(details).toContainText(noData)
    await expect(details).toContainText(zh ? '上次记录：62.5%' : 'Last known: 62.5%')
    await expect(details.getByRole('progressbar')).toHaveCount(0)
    await page.goto('/admin/allowances')
    const card = page.getByTestId('allowance-provider-team')
    await expect(card).toContainText(cached)
    await expect(card).toContainText(noData)
    const check = card.getByRole('button', { name: zh ? '刷新 Design team' : 'Refresh Design team' })
    snapshots[0] = failed('visibility_disabled', true)
    await check.click()
    await expect(card).toContainText(hidden)
    await expect(card).toContainText(cached)
    await expect(card.getByRole('progressbar', { includeHidden: true })).toHaveCount(0)
    // 缓存超过保留期后，后端只返回当前错误，不能继续展示上次的值或账户信息。
    snapshots[0] = failed('permission_denied')
    await check.click()
    await expect(card).toContainText(zh ? '上游拒绝了本次额度查询' : 'Upstream denied this allowance check')
    await expect(card).not.toContainText(/62\.5%|Teams Premium|RAW_UPSTREAM_SENTINEL/)
    await expect(card).not.toContainText(cached)
    snapshots[0] = team
    await page.getByRole('button', { name: zh ? '全部刷新' : 'Refresh all' }).click()
    await expect(card).not.toContainText(cached)
    await expect(card.getByText('62.5%', { exact: true })).toBeVisible()
    expect(posts).toEqual(Array(9).fill('/api/v1/provider-allowances/team/refresh'))
  })
}

test('a hold without readings supersedes the previous allowance error in the provider preview', async ({ page }) => {
  const posts = await mockAllowances(page, [
    {
      ...errorSnapshot,
      account_hold: { reason: 'account_suspended', held_at: '2026-12-01', updated_at: '2026-12-01' },
      error: { category: 'no_data', message: 'Previous error' },
    },
  ])
  await page.goto('/admin/providers')
  const link = page.getByRole('link', { name: 'Gamma account allowance details · Account hold' })
  await expect(link).toBeVisible()
  await expect(link).not.toContainText('Upstream returned no displayable quota data')
  await link.click()
  const details = page.getByRole('region', { name: 'Allowance details' })
  await expect(details).toContainText('Account hold')
  await expect(details).not.toContainText('Upstream returned no displayable quota data')
  expect(posts).toEqual([])

  await page.route('**/api/v1/provider-allowances/provider-gamma/refresh', (route) =>
    route.fulfill({ status: 503, json: { error: 'Refresh unavailable' } }),
  )
  await page.goto('/admin/allowances')
  const card = page.getByTestId('allowance-provider-provider-gamma')
  await card.getByRole('button', { name: 'Refresh Gamma account' }).click()
  await expect(card).toContainText('Provider allowances could not be loaded.')
  await expect(card).not.toContainText('Check failed')
  await expect(page.getByText('Account hold 1', { exact: true })).toBeVisible()
})

test('keeps the provider header and tabs in place when switching to allowance details', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1080 })
  await page.clock.setFixedTime(NOW)
  await mockAllowances(page, [{ ...freshSnapshot, allowances: currentOutage.allowances }])
  await page.goto('/admin/providers/provider-alpha?view=connection')

  const title = page.getByRole('heading', { level: 1, name: freshSnapshot.provider_name })
  const header = page.locator('header').filter({ has: title })
  const tabs = page.getByRole('navigation', { name: 'Provider details' })
  const allowance = tabs.getByRole('link', { name: /Allowance alerts/ })
  await expect(allowance).toBeVisible()
  await expect(tabs.getByRole('link', { name: 'Upstream models' })).toBeVisible()
  await page.evaluate(() => document.fonts.ready)
  const links = await tabs.getByRole('link').all()
  const layout = () => Promise.all([header, title, tabs, ...links].map((item) => item.boundingBox()))
  const connectionLayout = await layout()

  await allowance.click()
  const details = page.getByRole('region', { name: 'Allowance details' })
  await expect(details).toBeVisible()
  expect(await layout()).toEqual(connectionLayout)
  expect(await tabs.evaluate((nav) => nav.scrollWidth - nav.clientWidth)).toBe(0)
  const body = (await details.boundingBox())!
  const frame = connectionLayout[0]!
  expect(body.width).toBeLessThan(frame.width)
  expect(body.x + body.width / 2).toBeCloseTo(frame.x + frame.width / 2, 0)

  await tabs.getByRole('link', { name: 'Connection settings' }).click()
  await expect(page).toHaveURL(/view=connection/)
  expect(await layout()).toEqual(connectionLayout)

  await page.setViewportSize({ width: 390, height: 844 })
  await allowance.click()
  await expect(details).toBeVisible()
  expect(await tabs.evaluate((nav) => nav.scrollWidth - nav.clientWidth)).toBeGreaterThan(0)
  const tops = await tabs
    .getByRole('link')
    .evaluateAll((nodes) => nodes.map((node) => node.getBoundingClientRect().top))
  expect(new Set(tops).size).toBe(1)
  await expect(allowance).toBeInViewport({ ratio: 1 })
  await page.reload()
  await expect(allowance).toHaveAttribute('aria-current', 'page')
  await expect(allowance).toBeInViewport({ ratio: 1 })
  const connection = tabs.getByRole('link', { name: 'Connection settings' })
  await connection.focus()
  await expect(connection).toBeInViewport({ ratio: 1 })
})

async function selectFilter(page: Page, label: string, option: string): Promise<void> {
  await page.getByRole('combobox', { name: label, exact: true }).click()
  await page.getByRole('option', { name: option, exact: true }).click()
}

function requestGate() {
  const { promise, resolve } = Promise.withResolvers<void>()
  return { promise, release: resolve }
}

test('keeps confirmed guards when an older passive batch read finishes after saving', async ({ page }) => {
  await page.clock.install()
  const snapshots = structuredClone([freshSnapshot])
  await mockAllowances(page, snapshots)
  const readStarted = requestGate()
  const releaseRead = requestGate()
  const readFinished = requestGate()
  try {
    await page.goto('/admin/allowances')
    const details = await openAllowance(page)
    const weekly = details.getByRole('switch', { name: 'Pause this provider when Weekly window is exhausted' })
    await expect(weekly).not.toBeChecked()
    const oldSnapshot = structuredClone(snapshots[0])
    await page.route(
      '**/api/v1/provider-allowances',
      async (route) => {
        readStarted.release()
        await releaseRead.promise
        try {
          await route.fulfill({
            json: { data: routePage([{ ...oldSnapshot, snapshot: oldSnapshot, refreshing: false }]) },
          })
        } finally {
          readFinished.release()
        }
      },
      { times: 1 },
    )
    await page.route('**/api/v1/provider-allowances/provider-alpha/guards', async (route) => {
      const { keys } = route.request().postDataJSON() as { keys: string[] }
      snapshots[0] = {
        ...snapshots[0],
        allowances: snapshots[0].allowances.map((item) => ({ ...item, guarded: keys.includes(item.key) })),
      }
      await route.fulfill({
        json: { data: { keys, target: { ...snapshots[0], snapshot: snapshots[0], refreshing: true } } },
      })
    })
    // 供应商页只被动同步列表，挂起一次保存前的批量读取。
    await page.clock.fastForward(60_001)
    await readStarted.promise
    await weekly.click()
    await expect(weekly).toBeChecked()
    await expect(weekly).toBeEnabled()

    releaseRead.release()
    await readFinished.promise
    await expect(details).toBeVisible()
    await expect(weekly).toBeChecked()
    await expect(details.getByText('Weekly window', { exact: true })).toBeVisible()
  } finally {
    releaseRead.release()
  }
})

test('publishes successful bulk refreshes and toasts the first target failure even when it finishes last', async ({
  page,
}) => {
  const snapshots: AllowanceFixture[] = [freshSnapshot, staleSnapshot, errorSnapshot]
  await mockAllowances(page, snapshots)
  const releaseFirstFailure = requestGate()
  const releaseSuccess = requestGate()
  const successStarted = requestGate()
  const laterFailureFinished = requestGate()
  await page.route('**/api/v1/provider-allowances/*/refresh', async (route) => {
    const path = new URL(route.request().url()).pathname
    if (path.includes('provider-alpha')) {
      await releaseFirstFailure.promise
      await route.fulfill({
        status: 400,
        json: { code: 'PROVIDER_ALLOWANCE_REFRESH_FAILED', error: 'Alpha refresh rejected' },
      })
    } else if (path.includes('provider-beta')) {
      successStarted.release()
      await releaseSuccess.promise
      snapshots[1] = {
        ...staleSnapshot,
        status: 'fresh',
        error: undefined,
        allowances: [
          {
            ...staleSnapshot.allowances[0],
            used_percent: 25,
            used: { value: 25, unit: 'requests' },
            condition: 'normal',
          },
        ],
      }
      await route.fulfill({ json: { data: snapshots[1] } })
    } else {
      await route.fulfill({
        status: 400,
        json: { code: 'PROVIDER_ALLOWANCE_UNAVAILABLE', error: 'Gamma refresh rejected' },
      })
      laterFailureFinished.release()
    }
  })
  try {
    await page.goto('/admin/allowances')
    const beta = page.getByTestId('allowance-provider-provider-beta')
    const details = await openAllowance(page, 'provider-beta', 'Beta account allowance details')
    await expect(details).toContainText('Last known: 0%')
    await expect(details.getByRole('progressbar')).toHaveCount(0)
    await expect(details.getByRole('switch', { name: /Weekly window · requests/ })).toBeEnabled()
    await page.goBack()
    await page.getByRole('button', { name: 'Refresh all' }).click()
    await Promise.all([successStarted.promise, laterFailureFinished.promise])
    releaseSuccess.release()
    await expect(beta).toContainText('75%')
    await expect(page.getByRole('button', { name: 'Refresh all' })).toBeDisabled()
    releaseFirstFailure.release()
    await expect(page.getByText(/Provider allowances could not be refreshed/)).toBeVisible()
    await expect(page.getByText(/Allowance data is no longer available/)).toHaveCount(0)
    await expect(page.getByRole('button', { name: 'Refresh all' })).toBeEnabled()
    await openAllowance(page, 'provider-beta', 'Beta account allowance details')
    await expect(details.getByRole('progressbar', { name: 'Weekly window · requests Remaining' })).toHaveAttribute(
      'aria-valuenow',
      '75',
    )
  } finally {
    releaseFirstFailure.release()
    releaseSuccess.release()
  }
})

for (const locale of ['en-US', 'zh-CN']) {
  test(`guard confirmation remains editable while upstream and metadata wait (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    const upstream = requestGate()
    const metadata = requestGate()
    const saveGate = requestGate()
    const saveStarted = requestGate()
    let saves = 0
    let snapshot = structuredClone(freshSnapshot)
    await mockProviders(page, [snapshot])
    const suspended = {
      suspended_at: '2026-09-01T12:00:00Z',
      triggered_keys: ['credits_balance'],
      earliest_reset_at: null,
    }
    await page.route('**/api/v1/provider-allowances**', async (route) => {
      const path = new URL(route.request().url()).pathname
      if (route.request().method() === 'PUT') {
        const { keys } = route.request().postDataJSON() as { keys: string[] }
        saves += 1
        saveStarted.release()
        if (saves === 1) await saveGate.promise
        snapshot = {
          ...snapshot,
          allowances: snapshot.allowances.map((item) => ({ ...item, guarded: keys.includes(item.key) })),
        }
        await route.fulfill({ json: { data: { keys, target: { ...snapshot, snapshot, refreshing: true } } } })
        return
      }
      if (path.endsWith('/provider-allowances')) {
        if (saves > 0) await metadata.promise
        await route.fulfill({ json: { data: routePage([{ ...snapshot, snapshot, refreshing: false }]) } })
        return
      }
      const captured = structuredClone(snapshot)
      if (saves > 0) await upstream.promise
      await route.fulfill({
        json: {
          data:
            saves > 1
              ? {
                  ...captured,
                  suspension: captured.allowances.find((item) => item.key === 'credits_balance')?.guarded
                    ? suspended
                    : null,
                  allowances: captured.allowances.map((item) =>
                    item.key === 'weekly'
                      ? { ...item, remaining: { value: 25, unit: 'tokens' }, used_percent: 75 }
                      : item,
                  ),
                }
              : captured,
        },
      })
    })
    try {
      await page.goto('/admin/allowances')
      const detailsName = locale === 'en-US' ? 'Alpha account allowance details' : 'Alpha account 额度详情'
      const details = await openAllowance(page, 'provider-alpha', detailsName)
      const weekly = details.getByRole('switch', {
        name: locale === 'en-US' ? 'Pause this provider when Weekly window is exhausted' : '每周窗口耗尽时暂停此供应商',
      })
      await weekly.click()
      await saveStarted.promise
      await expect(weekly).toHaveAttribute('aria-busy', 'true')
      await expect(weekly).not.toBeChecked()
      await expect(weekly).toBeDisabled()
      // 经过总览重新进入时仍在保存，不能按照旧快照再提交一组守护键。
      await page.goBack()
      await openAllowance(page, 'provider-alpha', detailsName)
      await expect(weekly).toBeDisabled()
      saveGate.release()
      await expect(weekly).toBeChecked()
      await expect(weekly).toBeEnabled()
      await expect(weekly).toHaveAttribute('aria-busy', 'false')
      const credits = details
        .getByRole('switch', {
          name:
            locale === 'en-US' ? 'Pause this provider when Account balance is exhausted' : '账户余额耗尽时暂停此供应商',
          exact: true,
        })
        .first()
      await credits.click()
      await expect(credits).toBeChecked()
      await expect(credits).toBeEnabled()
      await expect(details.getByTestId('allowance-suspension')).toHaveCount(0)
      upstream.release()
      await expect(details.getByTestId('allowance-suspension')).toBeVisible()
      await expect(weekly).toBeChecked()
      await expect(credits).toBeChecked()
      await expect(weekly).toBeEnabled()
      await expect(
        details.getByRole('progressbar', { name: locale === 'en-US' ? 'Weekly window Remaining' : '每周窗口 剩余' }),
      ).toHaveAttribute('aria-valuenow', '25')
      metadata.release()
    } finally {
      saveGate.release()
      upstream.release()
      metadata.release()
    }
  })

  test(`guards preserve missing keys and confirmed values (${locale})`, async ({ page }) => {
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    const submissions: string[][] = []
    await mockProviders(page, [freshSnapshot, errorSnapshot])
    let fail = false
    let snapshot = {
      ...freshSnapshot,
      missing_guarded_keys: ['old-window'],
      suspension: {
        suspended_at: '2026-09-01T12:00:00Z',
        triggered_keys: ['credits_balance'],
        earliest_reset_at: 1788883200000,
      },
    }
    await page.route('**/api/v1/provider-allowances**', async (route) => {
      const path = new URL(route.request().url()).pathname
      if (route.request().method() === 'PUT') {
        const { keys } = route.request().postDataJSON() as { keys: string[] }
        submissions.push(keys)
        if (fail) {
          await route.fulfill({ status: 400, json: { error: 'Guard update rejected' } })
          return
        }
        snapshot = {
          ...snapshot,
          missing_guarded_keys: keys.includes('old-window') ? ['old-window'] : [],
          allowances: snapshot.allowances.map((item) => ({ ...item, guarded: keys.includes(item.key) })),
        }
        await route.fulfill({ json: { data: { keys, target: { ...snapshot, snapshot, refreshing: true } } } })
        return
      }
      await route.fulfill({
        json: {
          data: path.endsWith('/provider-allowances')
            ? routePage([
                { ...snapshot, snapshot, refreshing: false },
                { ...errorSnapshot, snapshot: errorSnapshot, refreshing: false },
              ])
            : path.includes('provider-gamma')
              ? errorSnapshot
              : snapshot,
        },
      })
    })
    await page.goto('/admin/allowances')
    const detailsName = locale === 'en-US' ? 'Alpha account allowance details' : 'Alpha account 额度详情'
    const moreActionsName = locale === 'en-US' ? 'More actions for Alpha account' : 'Alpha account 的更多操作'
    // 暂停状态在总览中直接可见，查看原因不会触发卡片导航。
    await expect(page.getByTestId('allowance-suspension').first()).toBeVisible()
    const pause = page
      .getByRole('button', { name: locale === 'en-US' ? 'Allowance paused' : '额度暂停', exact: true })
      .first()
    await pause.click()
    await expect(page.getByRole('tooltip')).toContainText('credits_balance')
    await pause.press('Escape')
    await expect(page.getByRole('tooltip')).not.toBeVisible()
    await expect(page).toHaveURL('/admin/allowances')
    const details = await openAllowance(page, 'provider-alpha', detailsName)
    const weekly = details.getByRole('switch', {
      name: locale === 'en-US' ? 'Pause this provider when Weekly window is exhausted' : '每周窗口耗尽时暂停此供应商',
    })
    await expect(
      details.getByText(locale === 'en-US' ? 'Pause trigger' : '暂停触发条目', { exact: true }),
    ).toBeVisible()
    await expect(details.getByText(/gpt-5\.3-codex-spark ·/)).toBeVisible()
    await expect(details.getByRole('switch')).toHaveCount(snapshot.allowances.length)
    await weekly.click()
    await expect.poll(() => submissions[0]).toEqual(['old-window', 'weekly'])
    await expect(weekly).toBeChecked()
    fail = true
    await weekly.click()
    await expect(
      details.getByRole('alert').filter({ hasText: locale === 'en-US' ? 'Request failed' : '请求失败' }),
    ).toBeVisible()
    await expect(weekly).toBeChecked()
    fail = false
    await details
      .getByRole('button', { name: locale === 'en-US' ? 'Stop pausing on old-window' : '不再因 old-window 暂停' })
      .first()
      .click()
    await expect.poll(() => submissions.at(-1)).toEqual(['weekly'])
    await expect(details.getByText('old-window', { exact: true })).toHaveCount(0)
    await expect(details.getByRole('link', { name: /Manage this connection|管理此连接/ })).toHaveCount(0)
    await details.getByRole('link', { name: locale === 'en-US' ? 'Connection settings' : '连接设置' }).click()
    await expect(page).toHaveURL('/admin/providers/provider-alpha?view=connection')
    await page.goBack()
    await expect(page).toHaveURL('/admin/providers/provider-alpha?view=allowance')
    await expect(weekly).toBeChecked()
    await page.goBack()
    await page.getByTestId('allowance-provider-provider-alpha').getByRole('button', { name: moreActionsName }).click()
    await page.getByRole('menuitem', { name: locale === 'en-US' ? 'Connection settings' : '连接设置' }).click()
    await expect(page).toHaveURL('/admin/providers/provider-alpha?view=connection')
    await page.evaluate(() =>
      localStorage.setItem(
        'stravia:allowances:filters-v1',
        JSON.stringify({ catalogFilter: 'github-copilot::default' }),
      ),
    )
    await page
      .getByRole('main')
      .getByRole('link', { name: locale === 'en-US' ? /^Allowance/ : /^额度/ })
      .click()
    await expect(page).toHaveURL('/admin/providers/provider-alpha?view=allowance')
    await expect(weekly).toBeChecked()
    await page.reload()
    await expect(weekly).toBeChecked()
    await expect(details.getByRole('button', { name: /old-window/ })).toHaveCount(0)
    await page.goto('/admin/allowances')
    await openAllowance(
      page,
      'provider-gamma',
      locale === 'en-US' ? 'Gamma account allowance details' : 'Gamma account 额度详情',
    )
    await expect(details.getByRole('switch')).toHaveCount(0)
  })
}

test('pauses invalid credentials without blocking healthy providers and resumes after repair', async ({ page }) => {
  await page.clock.install()
  let credentialStatus = 'invalid'
  let providerReads = 0
  let targetReads = 0
  const requests: string[] = []
  await page.route('**/api/v1/providers', async (route) => {
    providerReads++
    await route.fulfill({
      json: {
        data: routePage([
          { id: freshSnapshot.provider_id, credential_status: credentialStatus },
          { id: staleSnapshot.provider_id, credential_status: 'ok' },
        ]),
      },
    })
  })
  await page.route('**/api/v1/provider-allowances**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname
    const providerId = path.match(/provider-allowances\/([^/]+?)(?:\/refresh)?$/)?.[1]
    if (providerId) {
      requests.push(`${request.method()} ${providerId}`)
      await route.fulfill({ json: { data: providerId === freshSnapshot.provider_id ? freshSnapshot : staleSnapshot } })
      return
    }
    targetReads++
    await route.fulfill({
      json: {
        data: routePage(
          [freshSnapshot, staleSnapshot].map((snapshot) => ({
            provider_id: snapshot.provider_id,
            provider_name: snapshot.provider_name,
            catalog_provider_id: snapshot.catalog_provider_id,
            channel: snapshot.channel,
            snapshot: snapshot.provider_id === freshSnapshot.provider_id ? undefined : snapshot,
            refreshing: false,
          })),
        ),
      },
    })
  })
  await page.goto('/admin/allowances')
  const invalid = page.getByTestId(`allowance-provider-${freshSnapshot.provider_id}`)
  const healthy = page.getByTestId(`allowance-provider-${staleSnapshot.provider_id}`)
  const invalidRefresh = invalid.getByRole('button', { name: 'Refresh Alpha account' })
  await expect(invalidRefresh).toBeDisabled()
  await expect(invalid.getByTestId(`allowance-credential-invalid-${freshSnapshot.provider_id}`)).toBeVisible()
  await invalid.getByRole('button', { name: 'More actions for Alpha account' }).click()
  await expect(page.getByRole('menuitem', { name: 'Allowance', exact: true })).toHaveAttribute(
    'href',
    `/admin/providers/${freshSnapshot.provider_id}?view=allowance`,
  )
  await page.keyboard.press('Escape')
  await expect(invalid.getByRole('link', { name: 'Manage providers', exact: true })).toHaveAttribute(
    'href',
    `/admin/providers/${freshSnapshot.provider_id}?view=connection`,
  )
  await expect(page.getByTestId(`allowance-loading-${freshSnapshot.provider_id}`)).toHaveCount(0)
  await healthy.getByRole('button', { name: 'Refresh Beta account' }).click()
  await expect.poll(() => requests).toContain(`POST ${staleSnapshot.provider_id}`)
  await page.getByRole('button', { name: 'Refresh all' }).click()
  await expect.poll(() => requests.filter((request) => request === `POST ${staleSnapshot.provider_id}`).length).toBe(2)
  const readsBeforePoll = { providers: providerReads, targets: targetReads }
  await page.clock.fastForward(60_001)
  await expect.poll(() => providerReads).toBeGreaterThan(readsBeforePoll.providers)
  await expect.poll(() => targetReads).toBeGreaterThan(readsBeforePoll.targets)
  expect(requests.filter((request) => request.endsWith(freshSnapshot.provider_id))).toEqual([])

  credentialStatus = 'ok'
  await page.clock.fastForward(60_001)
  await expect(invalidRefresh).toBeEnabled()
  expect(requests.filter((request) => request === `GET ${freshSnapshot.provider_id}`)).toEqual([])
  await invalidRefresh.click()
  await expect.poll(() => requests).toContain(`POST ${freshSnapshot.provider_id}`)
  await expect(invalid.getByTestId(`allowance-credential-invalid-${freshSnapshot.provider_id}`)).toHaveCount(0)
})

test('pauses immediately when a snapshot reports persisted credential invalidation', async ({ page }) => {
  await page.clock.install()
  let credentialStatus = 'ok'
  const invalidSnapshot = {
    ...freshSnapshot,
    status: 'stale',
    error: {
      category: 'authentication',
      message: 'Credential invalid; allowance fetching is paused until the credential is updated.',
    },
  }
  const snapshots: AllowanceFixture[] = [freshSnapshot, staleSnapshot]
  const posts = await mockAllowances(page, snapshots)
  await page.route('**/api/v1/providers', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          { id: freshSnapshot.provider_id, credential_status: credentialStatus },
          { id: staleSnapshot.provider_id, credential_status: 'ok' },
        ]),
      },
    })
  })
  await page.goto('/admin/allowances')
  const provider = page.getByTestId(`allowance-provider-${freshSnapshot.provider_id}`)
  const refresh = provider.getByRole('button', { name: 'Refresh Alpha account' })
  await expect(refresh).toBeEnabled()
  snapshots[0] = invalidSnapshot
  credentialStatus = 'invalid'
  await refresh.click()
  await expect(refresh).toBeDisabled()
  await expect(provider.getByTestId(`allowance-credential-invalid-${freshSnapshot.provider_id}`)).toBeVisible()
  await expect(provider.getByText(/44[.,]3/)).toBeVisible()
  await expect(provider).not.toContainText('Model may run out')
  await page.getByRole('button', { name: 'Refresh all' }).click()
  await expect.poll(() => posts.filter((path) => path.includes(staleSnapshot.provider_id)).length).toBe(1)
  expect(posts.filter((path) => path.includes(freshSnapshot.provider_id))).toHaveLength(1)
  snapshots[0] = freshSnapshot
  credentialStatus = 'ok'
  await page.clock.fastForward(60_001)
  await expect(refresh).toBeEnabled()
  await refresh.click()
  await expect.poll(() => posts.filter((path) => path.includes(freshSnapshot.provider_id)).length).toBe(2)
})

test('renders the cards, shared summary, timeline, forecast, model details, and refresh actions', async ({ page }) => {
  await page.clock.setFixedTime(new Date('2026-09-02T12:00:00Z'))
  const posts = await mockAllowances(page, [
    errorSnapshot,
    currentOutage,
    freshSnapshot,
    { ...staleSnapshot, provider_id: 'old', provider_name: 'Historical account' },
  ])
  await page.goto('/allowances?view=matrix')

  await expect(page.getByRole('heading', { name: 'Allowance overview' })).toBeVisible()
  const cards = page.getByRole('list', { name: 'Allowance cards' })
  await expect(cards).toBeVisible()
  await expect(page.getByRole('region', { name: 'Allowance cards' })).toBeVisible()
  await expect(cards.getByText('Alpha account')).toBeVisible()
  await expect(cards.getByText('Beta account')).toBeVisible()
  await expect(cards.getByText('Gamma account')).toBeVisible()
  await expect(cards.getByText('Weekly window', { exact: true })).toBeVisible()
  await expect(cards.getByText('Weekly window · requests', { exact: true })).toHaveCount(2)
  await expect(cards.getByText('Stale', { exact: true })).toBeVisible()
  await expect(cards.getByText('Unavailable', { exact: true })).toBeVisible()
  await expect(cards.getByText('Exhausted', { exact: true }).first()).toBeVisible()
  await expect(cards.getByText('0.00 USD')).toBeVisible()
  // 币种后缀 key（credits_balance_cny）与普通 credits_balance 共用同一标签展示
  await expect(cards.getByText('9.99 CNY')).toBeVisible()
  await expect(cards.getByText('Account balance', { exact: true })).toHaveCount(2)
  await expect(cards.getByText('Showing the last successful result because this refresh failed.')).toBeVisible()
  await expect(cards.getByText('Reconnect this provider or update its credential.')).toBeVisible()

  const conditionSummary = page.getByRole('region', { name: 'Allowance summary' })
  const timelineToggle = page.getByRole('button', { name: 'Reset timeline' })
  const forecastToggle = page.getByRole('button', { name: 'Exhaustion forecast' })
  const timelinePanel = page.getByRole('region', { name: 'Reset timeline' })
  const forecastPanel = page.getByRole('region', { name: 'Exhaustion forecast' })
  await expect(conditionSummary.getByText('Exhausted', { exact: true })).toBeVisible()
  await expect(conditionSummary.getByText(/Lowest usable remaining/)).toBeVisible()
  // 汇总只统计并定位例外；耗尽项明细按需展开
  const emptyWindows = page.getByTestId('allowance-empty-windows')
  await expect(emptyWindows).toHaveCount(0)
  await conditionSummary.getByRole('button', { name: 'Exhausted items (1)' }).click()
  await expect(emptyWindows).toContainText('Beta account')
  await expect(emptyWindows).toContainText('Weekly window')
  await expect(emptyWindows).not.toContainText('Alpha account')
  await expect(timelinePanel).toHaveCount(0)
  await expect(forecastPanel).toHaveCount(0)

  await forecastToggle.click()
  await expect(forecastPanel).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Exhaustion forecast' })).toBeVisible()
  await expect(timelinePanel).toHaveCount(0)
  // 预报依据收进问号，不再常驻
  await expect(page.getByText('Based on the current window')).toHaveCount(0)
  await expect(forecastPanel.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', 'Exhausted 1')
  await expect(forecastPanel.getByTestId('allowance-forecast-will-exhaust')).toHaveAttribute(
    'aria-label',
    'Will exhaust 1',
  )
  await expect(forecastPanel.getByTestId('allowance-forecast-no-risk')).toHaveAttribute('aria-label', 'No risk 1')
  await forecastPanel.getByRole('button', { name: 'Exception details (2)' }).click()
  await expect(forecastPanel).toContainText('exhausted at')
  await expect(forecastPanel).toContainText('gpt-5.3-codex-spark · Weekly may exhaust')

  await timelineToggle.click()
  await expect(forecastPanel).toHaveCount(0)
  await expect(timelinePanel).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Reset timeline' })).toBeVisible()
  const timeline = page.getByRole('list', { name: 'Reset timeline' })
  const alphaReset = timeline.getByRole('button', { name: /Locate Alpha account · Weekly window/ })
  const betaReset = timeline.getByRole('button', { name: /Locate Beta account · Weekly window/ })
  const alphaId = await alphaReset.getAttribute('aria-controls')
  const betaId = await betaReset.getAttribute('aria-controls')
  const alphaAllowance = cards.locator(`[id=${JSON.stringify(alphaId)}]`)
  const normalBackground = await alphaAllowance.evaluate((element) => getComputedStyle(element).backgroundColor)
  await alphaReset.hover()
  await expect(cards.locator('[data-highlighted="true"]')).toHaveAttribute('id', alphaId!)
  await expect
    .poll(() => alphaAllowance.evaluate((element) => getComputedStyle(element).backgroundColor))
    .not.toBe(normalBackground)
  await betaReset.hover()
  await expect(cards.locator('[data-highlighted="true"]')).toHaveAttribute('id', betaId!)
  await page.mouse.move(0, 0)
  await expect(cards.locator('[data-highlighted="true"]')).toHaveCount(0)
  await expect(alphaAllowance).toHaveCSS('background-color', normalBackground)
  await alphaReset.focus()
  await expect(cards.locator('[data-highlighted="true"]')).toHaveAttribute('id', alphaId!)
  await betaReset.focus()
  await expect(cards.locator('[data-highlighted="true"]')).toHaveAttribute('id', betaId!)
  await page.getByRole('textbox', { name: 'Search providers' }).focus()
  await expect(cards.locator('[data-highlighted="true"]')).toHaveCount(0)
  await alphaReset.click()
  await expect(alphaAllowance).toBeFocused()
  await expect(page).toHaveURL(/\/allowances(?:\?|$)/)

  // 套餐帮助区分连接，账号标识只在供应商详情中可见。
  const plan = page.getByTestId('allowance-plan-provider-alpha')
  await expect(plan).toBeVisible()
  await expect(plan).toHaveAttribute('aria-label', 'Plan: Pro')
  await expect(cards).not.toContainText('alpha@example.test')
  const details = await openAllowance(page)
  await expect(details.getByTestId('allowance-account-provider-alpha')).toHaveText('alpha@example.test')
  await expect(details.getByText('Projected remaining at reset: 24.5%')).toBeVisible()
  await expect(details.getByRole('heading', { name: 'Account allowance' })).toBeVisible()
  await expect(details.getByRole('heading', { name: 'Model allowances' })).toBeVisible()
  await expect(details.getByText('gpt-5.3-codex-spark · Weekly')).toBeVisible()
  await expect(details.getByText('Waiting for update')).toBeVisible()
  await page.goBack()

  await openAllowance(page, 'provider-beta', 'Beta account allowance details')
  await expect(details.getByTestId('allowance-account-provider-beta')).toHaveCount(0)
  await expect(details.getByText('Weekly window · requests', { exact: true })).toBeVisible()
  await page.goBack()

  await page.getByRole('button', { name: 'Refresh all' }).click()
  await expect.poll(() => posts).toContain('/api/v1/provider-allowances/provider-alpha/refresh')
  await expect.poll(() => posts).toContain('/api/v1/provider-allowances/provider-beta/refresh')
  await expect.poll(() => posts).toContain('/api/v1/provider-allowances/provider-gamma/refresh')
  await cards.getByRole('button', { name: 'Refresh Alpha account' }).click()
  await expect
    .poll(() => posts.filter((path) => path === '/api/v1/provider-allowances/provider-alpha/refresh').length)
    .toBe(2)
})

test('renders provider shells first and fills each group as its snapshot arrives', async ({ page }) => {
  let releaseSnapshot!: () => void
  const gate = new Promise<void>((resolve) => (releaseSnapshot = resolve))
  await page.route('**/api/v1/provider-allowances**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname
    const providerId = path.match(/provider-allowances\/([^/]+)$/)?.[1]
    if (providerId && providerId !== 'refresh' && request.method() === 'GET') {
      await gate
      await route.fulfill({ json: { data: freshSnapshot } })
      return
    }
    await route.fulfill({
      json: {
        data: routePage([
          {
            provider_id: freshSnapshot.provider_id,
            provider_name: freshSnapshot.provider_name,
            catalog_provider_id: freshSnapshot.catalog_provider_id,
            channel: freshSnapshot.channel,
            refreshing: true,
          },
        ]),
      },
    })
  })
  await page.goto('/admin/allowances')

  const cards = page.getByRole('list', { name: 'Allowance cards' })
  const conditionSummary = page.getByRole('region', { name: 'Allowance summary' })
  // 组头先行渲染；快照到达前行区与聚合区各自转圈，不出全屏骨架
  await expect(cards.getByText('Alpha account')).toBeVisible()
  await expect(cards.getByTestId('allowance-loading-provider-alpha')).toBeVisible()
  await expect(cards.getByText('Weekly window', { exact: true })).toHaveCount(0)
  await expect(conditionSummary.getByText('Normal', { exact: true })).toHaveCount(0)

  releaseSnapshot()
  await expect(cards.getByText('Weekly window', { exact: true })).toBeVisible()
  await expect(cards.getByTestId('allowance-loading-provider-alpha')).toHaveCount(0)
  await expect(conditionSummary.getByText('Normal', { exact: true })).toBeVisible()
})

test('shows all model allowances directly and distinguishes unknown utilization from zero', async ({ page }) => {
  await mockAllowances(page, [
    {
      ...freshSnapshot,
      models: [
        freshSnapshot.models[0],
        { model: 'gpt-5.4', allowances: [{ ...freshSnapshot.models[0].allowances[0], label: 'GPT-5.4 window' }] },
      ],
    },
  ])
  await page.goto('/admin/allowances')
  const details = await openAllowance(page)
  await expect(details.getByText('gpt-5.3-codex-spark · Weekly')).toBeVisible()
  await expect(details.getByText('gpt-5.4 · GPT-5.4 window')).toBeVisible()
  await expect(details.getByRole('table')).toHaveCount(0)
  await expect(details.getByRole('progressbar', { name: 'Weekly window Remaining' })).toHaveAttribute(
    'aria-valuenow',
    '44.375',
  )
  // 余额没有上限可对照，不画进度条，避免把“未知比例”渲染成 0%
  await expect(details.getByRole('progressbar', { name: /Account balance/ })).toHaveCount(0)
})

for (const width of [320, 390, 1440]) {
  test(`compares shared pools without reordering windows when risk changes (${width}px)`, async ({ page }) => {
    await page.setViewportSize({ width, height: 844 })
    await page.emulateMedia({ colorScheme: 'dark' })
    await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
    await page.clock.setFixedTime(new Date('2026-12-16T02:54:00Z'))
    const quota = (pool: string, weekly: boolean, used: number) => ({
      key: `bucket:${pool}:${weekly ? 'long' : 'short'}`,
      label: `${pool} / ${weekly ? 'Weekly Limit Remaining (weekly)' : 'Five Hour Limit Remaining (5h)'}`,
      kind: 'quota_window',
      window_seconds: weekly ? 604800 : 18000,
      used_percent: used,
      remaining: { value: 0, unit: 'unknown' },
      condition: used > 80 ? 'tight' : 'normal',
      guarded: pool === 'Gemini Models',
      reset_at: weekly ? Date.parse('2026-12-20T09:09:24Z') : Date.parse('2026-12-16T07:09:52Z'),
      forecast:
        used > 80 ? { status: 'will_exhaust', exhausts_at: Date.parse('2026-12-17T00:00:00Z') } : { status: 'unknown' },
    })
    const snapshot = {
      ...freshSnapshot,
      provider_name: 'Antigravity7',
      catalog_provider_id: 'antigravity',
      plan_label: 'Google AI Pro',
      allowances: [
        quota('Gemini Models', true, 93.22),
        quota('Claude and GPT models', true, 0),
        quota('Gemini Models', false, 0.03),
        quota('Claude and GPT models', false, 0),
      ],
      models: [],
    }
    await mockAllowances(page, [snapshot])
    await page.goto('/admin/allowances')
    const card = page.getByTestId('allowance-provider-provider-alpha')
    await expect(card.getByRole('table')).toHaveCount(0)
    const groups = card.getByRole('group')
    const claudeGpt = card.getByRole('group', { name: 'Claude / GPT' })
    const gemini = card.getByRole('group', { name: 'Gemini' })
    const readings = groups.getByRole('listitem')
    await expect(groups).toHaveCount(2)
    await expect(groups.nth(0)).toHaveAccessibleName('Claude / GPT')
    await expect(groups.nth(1)).toHaveAccessibleName('Gemini')
    await expect(readings).toContainText(['5 小时', '每周', '5 小时', '每周'])
    await expect(readings).toContainText(['100%', '100%', '99.97%', '6.78%'])
    await expect(gemini.getByRole('listitem').nth(1)).toContainText('预计耗尽')
    await expect(gemini.getByRole('listitem').nth(1)).toContainText('4 天 6 小时后重置')
    await expect(card).toContainText('下次重置：4 小时 15 分钟后')
    await expect(claudeGpt).not.toContainText('预计耗尽')
    await expect(card.getByRole('switch')).toHaveCount(0)
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(width)
    await page.screenshot({ path: test.info().outputPath(`shared-pools-${width}.png`) })
    const search = page.getByRole('textbox', { name: '搜索供应商' })
    await search.fill('Claude / GPT 5h')
    await expect(readings).toHaveCount(4)
    await search.clear()
    await page.getByRole('tab', { name: '已用' }).click()
    await expect(readings).toContainText(['0%', '0%', '0.03%', '93.22%'])
    snapshot.allowances[0] = quota('Gemini Models', true, 0)
    snapshot.allowances[3] = quota('Claude and GPT models', false, 90)
    await card.getByRole('button', { name: '刷新 Antigravity7' }).click()
    await expect(readings).toContainText(['90%', '0%', '0.03%', '0%'])
    await expect(claudeGpt.getByRole('listitem').first()).toContainText('预计耗尽')
    await expect(gemini).not.toContainText('预计耗尽')
    // 整张卡片可点击：直接点数值也能进入供应商额度页。
    await readings.first().scrollIntoViewIfNeeded()
    const firstReading = (await readings.first().boundingBox())!
    await page.mouse.click(firstReading.x + firstReading.width / 2, firstReading.y + firstReading.height / 2)
    await expect(page).toHaveURL('/admin/providers/provider-alpha?view=allowance')
    const details = page.getByRole('main')
    await expect(details.getByRole('switch')).toHaveCount(4)
    await expect(details).toContainText('剩余 10%')
    await expect(details).toContainText('已用 90%')
    await expect(details).toContainText(/预计.*耗尽/)
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(width)
  })
}

test('keeps model alerts visible beyond the preview and does not merge unknown or disabled pools', async ({ page }) => {
  const weekly = { ...freshSnapshot.allowances[0], key: 'weekly' }
  const requests = {
    key: 'requests',
    label: 'Calls',
    kind: 'request_allowance',
    guarded: false,
    remaining: { value: 6, unit: 'requests' },
    limit: { value: 10, unit: 'requests' },
    forecast: { status: 'unknown' },
  }
  await mockAllowances(page, [
    {
      ...freshSnapshot,
      allowances: [
        requests,
        { ...weekly, key: 'new', label: 'New group / weekly' },
        {
          ...weekly,
          key: 'disabled',
          label: 'Gemini Models / Weekly Limit Remaining (weekly) (disabled)',
          condition: undefined,
        },
      ],
      models: ['A', 'B', 'C', 'D', 'E'].map((model) => ({
        model,
        allowances:
          model === 'E'
            ? [
                { ...weekly, used_percent: 100, condition: 'exhausted' },
                { ...weekly, key: '5h', used_percent: 0 },
              ]
            : [weekly],
      })),
    },
  ])
  await page.goto('/admin/allowances')
  const card = page.getByTestId('allowance-provider-provider-alpha')
  await expect(card.getByRole('table')).toHaveCount(0)
  const groups = card.getByRole('group')
  await expect(card).toContainText('6 / 10 requests')
  await expect(card).toContainText('New group / weekly')
  await expect(card).toContainText('Disabled: 1')
  await expect(card).not.toContainText('(disabled)')
  await expect(card).not.toContainText('—')
  await expect(groups).toHaveCount(4)
  for (const name of ['A', 'B', 'C', 'E']) await expect(card.getByRole('group', { name })).toBeVisible()
  await expect(card.getByRole('group', { name: 'D' })).toHaveCount(0)
  await expect(card.getByRole('group', { name: 'A' }).getByRole('listitem')).toHaveCount(1)
  const groupE = card.getByRole('group', { name: 'E' })
  await expect(groupE.getByRole('listitem')).toContainText(['100%', '0%'])
  await expect(groupE).toContainText('Model exhausted')
  const search = page.getByRole('textbox', { name: 'Search providers' })
  await search.fill('5 hours')
  await expect(groups).toHaveCount(5)
  await expect(card.getByRole('group', { name: 'D' })).toBeVisible()
  await search.clear()
  await expect(card.getByRole('group', { name: 'D' })).toHaveCount(0)
  await card.getByRole('button', { name: 'Show more models (1)' }).click()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(groups).toHaveCount(5)
  await expect(card.getByRole('group', { name: 'D' })).toBeVisible()
  await expect(card).toContainText('Disabled: 1')
  await expect(card).not.toContainText('(disabled)')
  const details = await openAllowance(page)
  await expect(details).toContainText('(disabled)')
  await expect(details).toContainText('D · Weekly window')
})

test('remembers the overview display mode without changing provider readings', async ({ page }) => {
  await mockAllowances(page, [freshSnapshot, staleSnapshot])
  await page.goto('/admin/allowances')
  const cards = page.getByRole('list', { name: 'Allowance cards' })
  const alpha = cards.getByTestId('allowance-provider-provider-alpha')
  const beta = cards.getByTestId('allowance-provider-provider-beta')
  const remaining = page.getByRole('tab', { name: 'Remaining' })
  const used = page.getByRole('tab', { name: 'Used' })
  await expect(remaining).toHaveAttribute('aria-selected', 'true')
  await expect(alpha).toContainText('44.38%')
  await expect(alpha).toContainText('9.99 CNY')

  await used.click()
  await expect(used).toHaveAttribute('aria-selected', 'true')
  await expect(alpha).toContainText('55.63%')
  await expect(alpha).not.toContainText('44.38%')
  await expect(beta).toContainText('111.25 / 100 requests')
  // 账户余额本身就是剩余金额，不随显示方式变化
  await expect(alpha).toContainText('9.99 CNY')
  const details = await openAllowance(page)
  await expect(details).toContainText('9.99 CNY')
  await expect(details).toContainText('Remaining 44.38 tokens')
  await expect(details).toContainText('Used 55.63 / 100 tokens')
  await expect(details.getByRole('tab', { name: /Remaining|Used/ })).toHaveCount(0)
  await expect(details.getByRole('progressbar', { name: 'Weekly window Remaining' })).toHaveAttribute(
    'aria-valuenow',
    '44.375',
  )
  await page.goBack()
  await expect(used).toHaveAttribute('aria-selected', 'true')
  await page.reload()
  await expect(page.getByRole('tab', { name: 'Used' })).toHaveAttribute('aria-selected', 'true')
  await expect(cards.getByTestId('allowance-provider-provider-alpha')).toContainText('55.63%')
})

for (const { locale, width, monthly, trial, bonus, used, unit } of [
  {
    locale: 'en-US',
    width: 1440,
    monthly: 'Monthly window',
    trial: 'Free trial',
    bonus: 'Bonus',
    used: 'Used',
    unit: 'credits',
  },
  { locale: 'zh-CN', width: 375, monthly: '每月窗口', trial: '免费试用', bonus: '赠送额度', used: '已用', unit: '点' },
]) {
  test(`shows Kiro credit pools on the allowance card (${locale}, ${width}px)`, async ({ page }) => {
    await page.setViewportSize({ width, height: 900 })
    await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
    const quota = (key: string, label: string, spent: number, cap: number) => ({
      key,
      label,
      kind: 'quota_window',
      guarded: false,
      used: { value: spent, unit: 'credits' },
      remaining: { value: cap - spent, unit: 'credits' },
      limit: { value: cap, unit: 'credits' },
      forecast: { status: 'unknown' },
    })
    await mockAllowances(page, [
      {
        ...freshSnapshot,
        provider_id: 'kiro-demo',
        provider_name: 'Kiro demo',
        catalog_provider_id: 'kiro',
        channel: 'default',
        guard_supported: false,
        plan_label: 'Kiro Pro',
        account_label: undefined,
        allowances: [
          quota('monthly', 'monthly', 8.125, 100),
          quota('trial', 'trial', 4.5, 20),
          quota('bonus_0_1', 'bonus', 0, 5),
          { ...quota('extra', 'Extra', 0, 12), used: undefined, remaining: undefined },
        ],
        models: [],
      },
      freshSnapshot,
    ])
    await page.goto('/admin/allowances')
    const provider = page.getByTestId('allowance-provider-kiro-demo')
    await expect(provider).toContainText(monthly)
    await expect(provider).toContainText(trial)
    await expect(provider).toContainText(bonus)
    await expect(provider).toContainText(`91.88 / 100.00 ${unit}`)
    await expect(provider).toContainText(`15.50 / 20.00 ${unit}`)
    await expect(provider).toContainText(`5.00 / 5.00 ${unit}`)
    await expect(provider).toContainText(`– / 12.00 ${unit}`)
    await expect(page.getByTestId('allowance-provider-provider-alpha')).toContainText('44.38%')
    await expect(provider).toContainText('Kiro Pro')
    await page.getByRole('tab', { name: used, exact: true }).click()
    await expect(provider).toContainText(`8.13 / 100.00 ${unit}`)
    await expect(provider).toContainText(`– / 12.00 ${unit}`)
    await expect(page.getByTestId('allowance-provider-provider-alpha')).toContainText('55.63%')
    const detailsName = locale === 'en-US' ? 'Kiro demo allowance details' : 'Kiro demo 额度详情'
    const details = await openAllowance(page, 'kiro-demo', detailsName)
    await expect(details).toContainText(`91.88 / 100.00 ${unit}`)
    await expect(details).toContainText(`15.50 / 20.00 ${unit}`)
    await expect(details).toContainText(`8.13 / 100.00 ${unit}`)
    await expect(details).toContainText(`0.00 / 5.00 ${unit}`)
    await expect(details).toContainText(`12.00 ${unit}`)
    await expect(details.getByRole('switch')).toHaveCount(0)
    expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBe(
      0,
    )
    await page.screenshot({ path: test.info().outputPath(`kiro-credits-${locale}.png`) })
  })
}

for (const width of [320, 1440, 2240]) {
  test(`fits mixed quotas and keeps daily, monthly and billing periods distinct (${width}px)`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1050 })
    await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
    const base = { kind: 'quota_window', guarded: false, forecast: { status: 'unknown' } }
    const period = (key: string, used_percent: number) => ({ ...base, key, label: key, used_percent })
    const amount = (value: number, unit: string) => ({ value, unit })
    const spend = {
      ...base,
      kind: 'balance',
      key: 'credits',
      label: 'Credit limit',
      used: amount(35, 'credits'),
      remaining: amount(65, 'credits'),
      limit: amount(100, 'credits'),
    }
    const calls = {
      ...base,
      kind: 'request_allowance',
      key: 'premium_interactions',
      label: 'Premium interactions',
      used: amount(114, 'requests'),
      remaining: amount(186, 'requests'),
      limit: amount(300, 'requests'),
      used_percent: 38,
    }
    const energy = {
      ...base,
      key: 'power',
      label: 'Energy',
      used: amount(2, 'kWh'),
      remaining: amount(8, 'kWh'),
      limit: amount(10, 'kWh'),
      used_percent: 20,
    }
    await mockAllowances(page, [
      {
        ...freshSnapshot,
        models: [{ model: 'Weekly only', allowances: [period('weekly', 15)] }],
        allowances: [
          period('billing_cycle', 5),
          period('monthly', 30),
          period('1d', 10),
          period('7d', 40),
          period('five_hour', 25),
          calls,
          spend,
          energy,
          ...freshSnapshot.allowances.slice(1),
          { ...base, key: 'night', label: 'Night pass', window_seconds: 86400, used_percent: 50 },
        ],
      },
    ])
    await page.goto('/admin/allowances')
    const card = page.getByTestId('allowance-provider-provider-alpha')
    await expect(card.getByRole('table')).toHaveCount(0)
    const primary = card.getByRole('group', { name: '主额度' }).getByRole('listitem')
    const model = card.getByRole('group', { name: 'Weekly only' }).getByRole('listitem')
    await expect(primary).toHaveCount(5)
    await expect(primary).toContainText(['5 小时', '每日', '每周', '每月', '计费周期'])
    await expect(primary).toContainText(['75%', '90%', '60%', '70%', '95%'])
    await expect(model).toHaveCount(1)
    await expect(model).toContainText(['每周'])
    await expect(model).toContainText(['85%'])
    await expect(card).not.toContainText('—')
    await expect(card.getByText('Night pass')).toBeVisible()
    const measured = card.getByRole('list', { name: '计量额度' })
    const balances = card.getByRole('list', { name: '余额', exact: true })
    await expect(measured).toContainText('消费限额')
    await expect(measured).toContainText('65.00 / 100.00 点')
    await expect(measured).toContainText('186 / 300 次请求')
    await expect(measured).toContainText('8 / 10 kWh')
    await expect(balances).toContainText('9.99 CNY')
    await expect(balances).toContainText('0.00 USD')
    await expect(balances.getByRole('progressbar', { includeHidden: true })).toHaveCount(0)
    await expect(measured.getByRole('progressbar', { includeHidden: true })).toHaveCount(3)
    const tracks = await card.getByRole('progressbar', { includeHidden: true }).evaluateAll((elements) =>
      elements.map((el) => {
        const { left, right } = el.getBoundingClientRect()
        return { left, right }
      }),
    )
    expect(tracks.length).toBeGreaterThan(1)
    for (const track of tracks.slice(1)) {
      expect(Math.abs(track.left - tracks[0].left)).toBeLessThan(1)
      expect(Math.abs(track.right - tracks[0].right)).toBeLessThan(1)
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(width)
    await page.screenshot({ path: test.info().outputPath(`mixed-${width}.png`) })
    await page.getByRole('tab', { name: '已用' }).click()
    await expect(primary).toContainText(['25%', '10%', '40%', '30%', '5%'])
    await expect(model).toContainText(['15%'])
    await expect(measured).toContainText('35.00 / 100.00 点')
    await expect(measured).toContainText('114 / 300 次请求')
    await expect(measured).toContainText('2 / 10 kWh')
    await expect(balances).toContainText('9.99 CNY')
    const details = await openAllowance(page, 'provider-alpha', 'Alpha account 额度详情')
    await expect(details).toContainText('65.00 / 100.00 点')
    await expect(details).toContainText('35.00 / 100.00 点')
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(width)
  })
}

test('distinguishes unlimited, unknown, disabled, and capped money from an ordinary balance', async ({ page }) => {
  const base = { guarded: false, forecast: { status: 'unknown' } }
  const usd = (value: number) => ({ value, unit: 'currency', currency: 'USD' })
  await mockAllowances(page, [
    {
      ...freshSnapshot,
      models: [],
      allowances: [
        { ...base, kind: 'quota_window', key: 'daily', label: 'Daily', used_percent: 0 },
        { ...base, kind: 'quota_window', key: 'monthly', label: 'Monthly' },
        {
          ...base,
          kind: 'quota_window',
          key: 'weekly',
          label: 'Weekly (disabled)',
          used_percent: 95,
          condition: 'tight',
          reset_at: NOW + HOUR,
        },
        {
          ...base,
          kind: 'balance',
          key: 'credits_unlimited',
          label: 'Unlimited credits',
          remaining: { value: 0, unit: 'credits' },
          forecast: { status: 'will_exhaust' },
        },
        {
          ...base,
          kind: 'balance',
          key: 'extra_usage',
          label: 'Extra usage',
          limit: usd(20),
          used: usd(8),
          remaining: usd(12),
        },
        { ...base, kind: 'balance', key: 'credits_balance', label: 'Balance', remaining: usd(5) },
      ],
    },
  ])
  await page.goto('/admin/allowances')
  const card = page.getByTestId('allowance-provider-provider-alpha')
  await expect(card.getByRole('table')).toHaveCount(0)
  const primary = card.getByRole('group', { name: 'Main quota' }).getByRole('listitem')
  await expect(primary).toHaveCount(2)
  await expect(primary).toContainText(['Daily', 'Monthly'])
  await expect(primary).toContainText(['100%', 'No data'])
  await expect(card.getByText('Disabled: 1')).toBeVisible()
  await expect(card).not.toContainText(/Alerts:|Tight|Will exhaust/)
  await expect(page.getByRole('region', { name: 'Allowance summary' })).toContainText('Lowest usable remaining 60%')
  await expect(card.getByText('Unlimited', { exact: true })).toBeVisible()
  await expect(card.getByRole('progressbar', { includeHidden: true })).toHaveCount(2)
  await expect(card.getByRole('list', { name: 'Metered allowances' })).toContainText('12.00 / 20.00 USD')
  await page.getByRole('tab', { name: 'Used' }).click()
  await expect(card.getByText('Unlimited', { exact: true })).toBeVisible()
  await expect(card.getByText('5.00 USD', { exact: true })).toBeVisible()
  await expect(card.getByRole('list', { name: 'Metered allowances' })).toContainText('8.00 / 20.00 USD')
  const details = await openAllowance(page)
  await expect(details.getByText('Weekly window (disabled)')).toBeVisible()
  await expect(details.getByRole('progressbar', { name: 'Extra usage Remaining' })).toHaveAttribute(
    'aria-valuenow',
    '60',
  )
  await expect(details).toContainText('Used 8.00 / 20.00 USD')
  await expect(details).not.toContainText('Will exhaust')
  await expect(details.getByRole('progressbar', { name: /disabled|Credits|balance|Monthly/ })).toHaveCount(0)
})

test('locates independent readings with the same guard key and period', async ({ page }) => {
  await page.clock.setFixedTime(new Date(NOW))
  const tokens = { ...resetWindow('5h', NOW + HOUR), window_seconds: 18000 }
  const credits = {
    ...tokens,
    used: { value: 4, unit: 'credits' },
    remaining: { value: 16, unit: 'credits' },
    limit: { value: 20, unit: 'credits' },
    used_percent: 20,
    reset_at: NOW + 2 * HOUR,
  }
  const snapshot = { ...freshSnapshot, allowances: [tokens, credits], models: [] }
  await mockAllowances(page, [snapshot])
  await page.goto('/admin/allowances')
  const card = page.getByTestId('allowance-provider-provider-alpha')
  await page.getByRole('button', { name: 'Reset timeline' }).click()
  const entries = page.getByRole('list', { name: 'Reset timeline' }).getByRole('button')
  await expect(entries).toHaveCount(2)
  await expect(entries.last()).toContainText('5-hour window · credits')
  await expect(card.getByRole('list', { name: 'Metered allowances' })).toContainText('5-hour window · credits')
  await entries.first().click()
  await expect(card.locator(':focus')).toContainText('90%')
  await entries.last().click()
  await expect(card.locator(':focus')).toContainText('16.00 / 20.00 credits')
  const creditsId = await entries.last().getAttribute('aria-controls')
  snapshot.allowances.reverse()
  credits.remaining.value = 15
  credits.used.value = 5
  credits.used_percent = 25
  await page.getByRole('button', { name: 'Refresh Alpha account' }).click()
  await expect(card).toContainText('15.00 / 20.00 credits')
  await expect(entries.last()).toHaveAttribute('aria-controls', creditsId!)
  await entries.last().click()
  await expect(card.locator(':focus')).toContainText('15.00 / 20.00 credits')
  const details = await openAllowance(page)
  await expect(details).toContainText('Remaining 90 tokens')
  await expect(details.getByRole('progressbar', { name: '5-hour window Remaining' })).toHaveAttribute(
    'aria-valuenow',
    '90',
  )
  await expect(details).toContainText('15.00 / 20.00 credits')
})

test('keeps allowance details visible when refresh replaces provider snapshots', async ({ page }) => {
  const alpha = structuredClone(freshSnapshot)
  const posts = await mockAllowances(page, [alpha, staleSnapshot])
  await page.goto('/admin/allowances')
  const cards = page.getByRole('list', { name: 'Allowance cards' })
  await expect(cards.getByText('Weekly window', { exact: true })).toBeVisible()
  await expect(cards.getByText('Weekly window · requests', { exact: true })).toBeVisible()
  await expect(cards.getByText('0.00 USD')).toBeVisible()
  const details = await openAllowance(page)
  await expect(details.getByText('0.00 USD')).toBeVisible()

  alpha.allowances[1].remaining.value = 12
  await details.getByRole('button', { name: 'Refresh', exact: true }).click()
  await expect.poll(() => posts).toContain('/api/v1/provider-allowances/provider-alpha/refresh')
  await expect(details.getByText('12.00 USD')).toBeVisible()
  await expect(details.getByText('Weekly window', { exact: true })).toBeVisible()

  await page.goBack()
  await expect(cards.getByText('12.00 USD')).toBeVisible()
  alpha.allowances[1].remaining.value = 24
  await page.getByRole('button', { name: 'Refresh all' }).click()
  await expect
    .poll(() => posts.filter((path) => path === '/api/v1/provider-allowances/provider-alpha/refresh').length)
    .toBe(2)
  await expect(cards.getByText('24.00 USD')).toBeVisible()
  await openAllowance(page)
  await expect(details.getByText('24.00 USD')).toBeVisible()
  await expect(details.getByText('Weekly window', { exact: true })).toBeVisible()
})

test('ignores an auxiliary zero balance even with a stale forecast', async ({ page }) => {
  await mockAllowances(page, [freshSnapshot])
  await page.goto('/admin/allowances')

  const cards = page.getByRole('list', { name: 'Allowance cards' })
  const provider = cards.getByTestId('allowance-provider-provider-alpha')
  const forecastPanel = page.getByRole('region', { name: 'Exhaustion forecast' })
  await expect(cards.getByText('0.00 USD')).toBeVisible()
  await expect(provider.getByText('Exhausted', { exact: true })).toHaveCount(0)
  await expect(
    page.getByRole('region', { name: 'Allowance summary' }).getByText('Normal', { exact: true }),
  ).toBeVisible()
  await expect(page.getByTestId('allowance-empty-windows')).toHaveCount(0)
  await page.getByRole('button', { name: 'Exhaustion forecast' }).click()
  await expect(forecastPanel.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', 'Exhausted 0')
  await expect(forecastPanel.getByTestId('allowance-forecast-no-risk')).toHaveAttribute('aria-label', 'No risk 1')

  await selectFilter(page, 'All allowance states', 'Exhausted')
  await expect(page.getByText('No allowances match these filters.')).toBeVisible()
})

test('a weekly block prevents a normal card and hides the ineffective session reset', async ({ page }) => {
  await page.clock.setFixedTime(new Date('2026-09-02T12:00:00Z'))
  await mockAllowances(page, [
    {
      ...freshSnapshot,
      models: [],
      allowances: [
        { ...freshSnapshot.allowances[0], condition: 'exhausted', used_percent: 100 },
        {
          ...freshSnapshot.allowances[0],
          key: '5h',
          label: 'Session',
          blocked_by: 'weekly',
          reset_at: Date.parse('2026-09-02T15:00:00Z'),
        },
        freshSnapshot.allowances[1],
      ],
    },
  ])
  await page.goto('/admin/allowances')
  const card = page.getByTestId('allowance-provider-provider-alpha')
  await expect(card).toContainText('Blocked by exhausted Weekly window')
  await expect(card).toContainText('Alerts: 1')
  await expect(card.getByRole('button', { name: 'Next reset in 6d 4h' })).toBeVisible()
  await expect(card).not.toContainText('Next reset in 3h')
  await page.getByRole('button', { name: 'Reset timeline' }).click()
  const resets = page.getByRole('list', { name: 'Reset timeline' }).getByRole('button')
  await expect(resets).toHaveCount(1)
  await expect(resets).toHaveAccessibleName(/Weekly window.*In 6d 4h/)
  await expect(page.getByRole('region', { name: 'Reset timeline' })).not.toContainText('In 3h')
  await selectFilter(page, 'All allowance states', 'Normal')
  await expect(card).toHaveCount(0)
})

test('search and all filters drive the same visible collection', async ({ page }) => {
  await page.clock.setFixedTime(new Date('2026-09-02T12:00:00Z'))
  await mockAllowances(page, [errorSnapshot, currentOutage, freshSnapshot])
  await page.goto('/admin/allowances')

  const cards = page.getByRole('list', { name: 'Allowance cards' })
  const search = page.getByRole('textbox', { name: 'Search providers' })
  const timelineToggle = page.getByRole('button', { name: 'Reset timeline' })
  const forecastToggle = page.getByRole('button', { name: 'Exhaustion forecast' })
  const timelinePanel = page.getByRole('region', { name: 'Reset timeline' })
  const forecastPanel = page.getByRole('region', { name: 'Exhaustion forecast' })

  await timelineToggle.click()
  await search.fill('alpha')
  await expect(cards.getByText('Alpha account')).toBeVisible()
  await expect(cards.getByText('Beta account')).toHaveCount(0)
  await expect(timelinePanel).toBeVisible()
  await expect(timelinePanel).not.toContainText('Beta account')
  await forecastToggle.click()
  await expect(timelinePanel).toHaveCount(0)
  await expect(forecastPanel.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', 'Exhausted 0')
  await expect(forecastPanel.getByTestId('allowance-forecast-no-risk')).toHaveAttribute('aria-label', 'No risk 1')

  await search.fill('Weekly')
  await expect(page.getByTestId('allowance-provider-provider-alpha')).toBeVisible()
  await expect(page.getByTestId('allowance-provider-provider-gamma')).toHaveCount(0)
  await search.fill('unmatched-window')
  await expect(page.getByText('No allowances match these filters.')).toBeVisible()
  await search.fill('')

  await selectFilter(page, 'All provider types', 'openai / codex')
  await expect(cards.getByText('Beta account')).toBeVisible()
  await expect(cards.getByText('Alpha account')).toHaveCount(0)
  await expect(forecastPanel).toBeVisible()
  await expect(forecastPanel.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', 'Exhausted 1')
  await expect(forecastPanel.getByTestId('allowance-forecast-will-exhaust')).toHaveAttribute(
    'aria-label',
    'Will exhaust 0',
  )
  await expect(forecastPanel).toContainText('Current windows are already exhausted')
  await timelineToggle.click()
  await expect(forecastPanel).toHaveCount(0)
  await expect(timelinePanel).toContainText('Beta account')
  await expect(timelinePanel).not.toContainText('Alpha account')

  await selectFilter(page, 'Provider type: openai / codex', 'All provider types')
  await selectFilter(page, 'All allowance states', 'Exhausted')
  await expect(cards.getByText('Alpha account')).toHaveCount(0)
  await expect(cards.getByText('Beta account')).toBeVisible()
  await expect(timelinePanel).toBeVisible()
  await expect(timelinePanel).toContainText('Beta account')
  await expect(timelinePanel).not.toContainText('Alpha account')
  await forecastToggle.click()
  await expect(forecastPanel.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', 'Exhausted 1')
  await expect(forecastPanel.getByTestId('allowance-forecast-will-exhaust')).toHaveAttribute(
    'aria-label',
    'Will exhaust 0',
  )

  await selectFilter(page, 'Allowance state: Exhausted', 'All allowance states')
  await selectFilter(page, 'All data states', 'Unavailable')
  await expect(cards.getByText('Gamma account')).toBeVisible()
  await expect(cards.getByText('Alpha account')).toHaveCount(0)
  await expect(forecastPanel).toBeVisible()
  await expect(forecastPanel.getByTestId('allowance-forecast-exhausted')).toHaveAttribute('aria-label', 'Exhausted 0')
  await expect(forecastPanel.getByTestId('allowance-forecast-will-exhaust')).toHaveAttribute(
    'aria-label',
    'Will exhaust 0',
  )
  await expect(forecastPanel.getByTestId('allowance-forecast-no-risk')).toHaveAttribute('aria-label', 'No risk 0')
  await timelineToggle.click()
  await expect(timelinePanel).not.toContainText('Alpha account')
  await expect(timelinePanel).not.toContainText('Beta account')
})

test('renders the empty and request-error states with recovery guidance', async ({ page }) => {
  await mockAllowances(page, [])
  await page.goto('/admin/allowances')
  await expect(page.getByRole('heading', { name: 'No allowance data available' })).toBeVisible()
  await expect(page.getByText(/Enable and connect a supported provider/)).toBeVisible()
  await expect(page.getByRole('link', { name: 'Manage providers' })).toHaveAttribute('href', '/admin/providers')
  // 没有支持对象时不显示无关的刷新入口与更新时间
  await expect(page.getByRole('button', { name: 'Refresh all' })).toHaveCount(0)
  await expect(page.getByText('Not updated yet')).toHaveCount(0)
  await expect(page.getByText(/^Updated /)).toHaveCount(0)

  await page.unroute('**/api/v1/provider-allowances**')
  await page.route('**/api/v1/provider-allowances**', async (route) => {
    await route.fulfill({ status: 503, json: { error: 'allowance backend unavailable' } })
  })
  await page.reload()
  await expect(page.getByRole('heading', { name: 'Provider allowances could not be loaded.' })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Retry' })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Refresh all' })).toHaveCount(0)
  await page.unroute('**/api/v1/provider-allowances**')
  await mockAllowances(page, [freshSnapshot])
  await page.getByRole('button', { name: 'Retry' }).click()
  await expect(page.getByRole('list', { name: 'Allowance cards' }).getByText('Alpha account')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Retry' })).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Refresh all' })).toBeVisible()
  await expect(
    page
      .getByRole('main')
      .locator('header')
      .getByText(/^Updated /),
  ).toBeVisible()
})

const NOW = Date.parse('2026-09-02T12:00:00Z')
const HOUR = 3_600_000

function resetWindow(key: string, resetAt: number | undefined, condition = 'normal') {
  return {
    key,
    guarded: false,
    label: `Window ${key}`,
    kind: 'quota_window',
    used: { value: 10, unit: 'tokens' },
    remaining: { value: 90, unit: 'tokens' },
    limit: { value: 100, unit: 'tokens' },
    used_percent: 10,
    reset_at: resetAt,
    condition,
    forecast: { status: 'no_risk' },
  }
}

function timelineSnapshot() {
  return {
    ...freshSnapshot,
    allowances: [
      // 168 小时内 12 条，其中第一条 tight；超出 168 小时 1 条（tight）；已过去与未知各 1 条不入轴
      ...Array.from({ length: 12 }, (_, index) =>
        resetWindow(
          `w${String(index + 1).padStart(2, '0')}`,
          NOW + (index + 1) * 3 * HOUR,
          index === 0 ? 'tight' : 'normal',
        ),
      ),
      resetWindow('far', NOW + 10 * 24 * HOUR, 'tight'),
      resetWindow('past', NOW - HOUR),
      resetWindow('unknown', undefined),
    ],
    models: [],
  }
}

test('counts down across views and waits for fresh evidence after the reset', async ({ page }) => {
  await page.clock.install({ time: NOW })
  const at = NOW + 150_000
  await mockAllowances(page, [{ ...freshSnapshot, allowances: [resetWindow('weekly', at, 'exhausted')], models: [] }])
  await page.goto('/admin/allowances')
  const card = page.getByTestId('allowance-provider-provider-alpha')
  const summary = page.getByRole('region', { name: 'Allowance summary' })
  await expect(summary).toContainText('Next reset in 2m')
  const countdown = card.getByRole('button', { name: 'Resets in 2m' })
  const localTime = await page.evaluate((ms) => new Date(ms).toTimeString().slice(0, 8), at)
  const hint = page.getByRole('tooltip')
  await countdown.hover()
  await expect(hint).toContainText(`2026 ${localTime}`)
  await page.mouse.move(0, 0)
  await expect(hint).toHaveCount(0)
  await summary.getByRole('button', { name: 'Next reset in 2m' }).focus()
  await expect(hint).toContainText(`2026 ${localTime}`)
  await page.getByRole('button', { name: 'Reset timeline' }).click()
  const timeline = page.getByRole('list', { name: 'Reset timeline' })
  await expect(timeline).toContainText('In 2m')
  await page.clock.fastForward(60_001)
  await expect(timeline).toContainText('In 1m')
  await expect(card).toContainText('Resets in 1m')
  await page.clock.setFixedTime(at - 1)
  await page.evaluate(() => window.dispatchEvent(new Event('focus')))
  await expect(timeline).toContainText('Resets soon')
  await page.clock.setFixedTime(at)
  await page.evaluate(() => window.dispatchEvent(new Event('focus')))
  await expect(timeline).toHaveCount(0)
  await summary.getByRole('button', { name: 'Waiting for update' }).focus()
  await expect(hint).toContainText(`2026 ${localTime}`)
  await expect(card).toContainText('Exhausted')
  await page.getByRole('button', { name: 'Exhaustion forecast' }).click()
  await page.getByRole('button', { name: 'Exception details (1)' }).click()
  await expect(page.getByTestId('allowance-forecast-items')).toContainText('is exhausted · Waiting for update')
})

test('timeline previews 10 resets within 168 hours, expands to all future resets and follows filters', async ({
  page,
}) => {
  await page.clock.setFixedTime(new Date(NOW))
  await mockAllowances(page, [timelineSnapshot()])
  await page.goto('/admin/allowances')

  await page.getByRole('button', { name: 'Reset timeline' }).click()
  const timeline = page.getByRole('list', { name: 'Reset timeline' })
  const entries = timeline.getByRole('button', { name: /^Locate / })
  await expect(entries).toHaveCount(10)
  await expect(timeline.getByRole('button', { name: /Window far/ })).toHaveCount(0)
  const expand = page.getByRole('button', { name: 'Expand all' })
  await expect(expand).toHaveAttribute('aria-expanded', 'false')

  await expand.click()
  // 全部未来重置：12 + 1；过去与未知从不入轴
  await expect(entries).toHaveCount(13)
  await expect(timeline.getByRole('button', { name: /Window far/ })).toHaveCount(1)
  await expect(timeline.getByRole('button', { name: /Window past/ })).toHaveCount(0)
  await expect(timeline.getByRole('button', { name: /Window unknown/ })).toHaveCount(0)
  // 卡片不受时间轴截断；过去窗口仍可查看，但不能覆盖下一次重置。
  const provider = page.getByTestId('allowance-provider-provider-alpha')
  await expect(provider.getByText(/^Next reset /)).toBeVisible()
  await expect(provider.getByText('Window w12', { exact: true })).toBeVisible()
  await expect(provider.getByText('Window past', { exact: true })).toBeVisible()
  await expect(provider.getByText('Window unknown', { exact: true })).toBeVisible()

  // 展开全部仍服从筛选，且展开状态跨筛选保留
  await selectFilter(page, 'All allowance states', 'Tight')
  await expect(entries).toHaveCount(2)
  await expect(page.getByRole('button', { name: 'Collapse', exact: true })).toHaveAttribute('aria-expanded', 'true')
  await selectFilter(page, 'Allowance state: Tight', 'All allowance states')
  await expect(entries).toHaveCount(13)

  await page.getByRole('button', { name: 'Collapse', exact: true }).click()
  await expect(entries).toHaveCount(10)
})

test('keeps timeline expansion across local filters and refreshes before navigating to the provider', async ({
  page,
}) => {
  await page.clock.setFixedTime(new Date(NOW))
  const snapshots = structuredClone([timelineSnapshot(), staleSnapshot])
  const posts = await mockAllowances(page, snapshots)
  await page.goto('/admin/allowances')

  const alpha = page.getByTestId('allowance-provider-provider-alpha')
  const link = alpha.getByRole('link', { name: 'Alpha account allowance details' })
  await expect(link).toBeVisible()
  await expect(alpha.getByText('alpha@example.test')).toHaveCount(0)

  await page.getByRole('button', { name: 'Reset timeline' }).click()
  await page.getByRole('button', { name: 'Expand all' }).click()
  const timeline = page.getByRole('list', { name: 'Reset timeline' })
  await expect(timeline.getByRole('button', { name: /^Locate / })).toHaveCount(13)
  await expect(timeline).not.toContainText('Beta account')
  const requests: string[] = []
  page.on('request', (request) => requests.push(request.url()))

  // 筛选不产生额外请求，时间轴展开状态保留。
  await page.getByRole('textbox', { name: 'Search providers' }).fill('beta')
  await expect(alpha).toHaveCount(0)
  await page.getByRole('textbox', { name: 'Search providers' }).fill('')
  await expect(link).toBeVisible()
  await expect(timeline.getByRole('button', { name: /^Locate / })).toHaveCount(13)

  await selectFilter(page, 'All provider types', 'openai-codex / codex')
  await expect(page.getByTestId('allowance-provider-provider-beta')).toHaveCount(0)
  await expect(link).toBeVisible()
  await expect(timeline.getByRole('button', { name: /^Locate / })).toHaveCount(13)
  await selectFilter(page, 'Provider type: openai-codex / codex', 'All provider types')

  // 搜索也命中供应商类型与渠道
  await page.getByRole('textbox', { name: 'Search providers' }).fill('openai-codex')
  await expect(alpha).toBeVisible()
  await expect(page.getByTestId('allowance-provider-provider-beta')).toHaveCount(0)
  await page.getByRole('textbox', { name: 'Search providers' }).fill('')

  // 展开与筛选不产生请求
  expect(requests.filter((url) => url.includes('provider-allowances'))).toEqual([])

  await page.getByRole('button', { name: 'Refresh all' }).click()
  await expect.poll(() => posts).toContain('/api/v1/provider-allowances/provider-alpha/refresh')
  await expect(page.getByRole('button', { name: 'Collapse', exact: true })).toHaveAttribute('aria-expanded', 'true')
  await expect(page.getByRole('button', { name: 'Refresh all' })).toBeEnabled()
  const details = await openAllowance(page)
  await expect(details.getByText('alpha@example.test')).toBeVisible()
  expect(requests.filter((url) => url.endsWith('/provider-allowances/provider-alpha'))).toEqual([])
  await details.getByRole('button', { name: 'Refresh', exact: true }).click()
  await expect
    .poll(() => posts.filter((path) => path === '/api/v1/provider-allowances/provider-alpha/refresh').length)
    .toBe(2)
  await expect(details.getByText('Window w12', { exact: true })).toBeVisible()
})

test('filters always name their dimension and stay reachable on narrow viewports', async ({ page }) => {
  await mockAllowances(page, [freshSnapshot, staleSnapshot, errorSnapshot])
  await page.goto('/admin/allowances')
  for (const name of ['All provider types', 'All allowance states', 'All data states']) {
    await expect(page.getByRole('combobox', { name, exact: true })).toBeVisible()
  }
  await selectFilter(page, 'All data states', 'Stale')
  await expect(page.getByRole('combobox', { name: 'Data state: Stale', exact: true })).toBeVisible()
  await expect(page.getByRole('combobox', { name: 'All provider types', exact: true })).toBeVisible()
  await expect(page.getByRole('combobox', { name: 'All allowance states', exact: true })).toBeVisible()
})

for (const width of [390, 320]) {
  test(`narrow Chinese layout at ${width}px keeps filter dimensions, quotas and pause reasons readable`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 800 })
    await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
    await page.clock.setFixedTime(new Date('2026-09-02T12:00:00Z'))
    await mockAllowances(page, [
      {
        ...freshSnapshot,
        suspension: {
          suspended_at: '2026-09-01T12:00:00Z',
          triggered_keys: ['weekly'],
          earliest_reset_at: 1788883200000,
        },
      },
      staleSnapshot,
    ])
    await page.goto('/admin/allowances')

    await page.getByRole('button', { name: '筛选 · 排序' }).click()
    for (const name of ['全部供应商类型', '全部额度状态', '全部数据状态']) {
      const filter = page.getByRole('combobox', { name, exact: true })
      await expect(filter).toBeVisible()
      const box = (await filter.boundingBox())!
      expect(box.x).toBeGreaterThanOrEqual(0)
      expect(box.x + box.width).toBeLessThanOrEqual(width)
    }
    // 首批额度不被汇总埋在折叠线以下
    const cards = page.getByRole('list', { name: '额度卡片' })
    const alpha = cards.getByTestId('allowance-provider-provider-alpha')
    await expect(alpha.getByText('每周窗口', { exact: true })).toBeVisible()
    const firstQuota = (await alpha.getByText('每周窗口', { exact: true }).boundingBox())!
    expect(firstQuota.y).toBeLessThan(800)
    // 暂停原因通过暂停提示直接可达，且点击不会离开总览。
    const pause = alpha.getByTestId('allowance-suspension')
    await pause.click()
    await expect(page.getByRole('tooltip')).toContainText('触发条目：weekly')
    await expect(page).toHaveURL('/admin/allowances')
    await expect(alpha.getByRole('link', { name: 'Alpha account 额度详情' })).toBeVisible()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await page.keyboard.press('Escape')
    await expect(page.getByRole('tooltip')).toHaveCount(0)
    // 时间轴定位可达
    await page.getByRole('button', { name: '重置时间轴' }).click()
    const locate = page.getByRole('list', { name: '重置时间轴' }).getByRole('button').first()
    await locate.scrollIntoViewIfNeeded()
    await locate.click()
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    )
    expect(overflow).toBeLessThanOrEqual(0)
  })
}

test('lays out allowance cards across responsive columns without horizontal overflow', async ({ page }) => {
  const snapshots = Array.from({ length: 5 }, (_, index) => ({
    ...freshSnapshot,
    provider_id: `provider-grid-${index + 1}`,
    provider_name: `Account ${index + 1}`,
    models: [],
  }))
  await mockAllowances(page, snapshots)
  const list = page.getByRole('list', { name: 'Allowance cards' })
  const columns = () =>
    list.evaluate((ul) => {
      const items = [...ul.children] as HTMLElement[]
      const firstTop = items[0].getBoundingClientRect().top
      return items.filter((item) => Math.abs(item.getBoundingClientRect().top - firstTop) < 2).length
    })

  await page.setViewportSize({ width: 1680, height: 900 })
  await page.goto('/admin/allowances')
  await expect(page.getByTestId('allowance-provider-provider-grid-5')).toBeVisible()
  // 常驻侧栏已移除，时间轴与预计耗尽默认关闭
  await expect(page.getByRole('region', { name: 'Reset timeline' })).toHaveCount(0)
  await expect(page.getByRole('region', { name: 'Exhaustion forecast' })).toHaveCount(0)

  for (const { width, expected } of [
    { width: 1680, expected: 4 },
    { width: 1360, expected: 3 },
    { width: 1024, expected: 2 },
    { width: 480, expected: 1 },
  ]) {
    await page.setViewportSize({ width, height: 900 })
    await expect.poll(columns).toBe(expected)
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    )
    expect(overflow).toBeLessThanOrEqual(0)
  }
})

test('hides unknown reset counts but keeps a reported zero', async ({ page }) => {
  await mockAllowances(page, [freshSnapshot, { ...staleSnapshot, resets: { remaining: 0, grants: [] } }])
  await page.goto('/admin/allowances')
  await expect(page.getByTestId('allowance-provider-provider-alpha')).toBeVisible()
  await expect(page.getByTestId('allowance-reset-count-provider-alpha')).toHaveCount(0)
  await expect(page.getByTestId('allowance-reset-count-provider-beta')).toHaveText('0 resets')
})

test('a failed overview refresh blocks resets on the provider tab until a successful check', async ({ page }) => {
  await mockAllowances(page, [
    {
      ...freshSnapshot,
      resets: { remaining: 1, grants: [{ id: 'grant-1', label: 'Weekly reset', remaining: 1, usable: true }] },
    },
  ])
  await page.route(
    '**/api/v1/provider-allowances/provider-alpha/refresh',
    (route) => route.fulfill({ status: 400, json: { error: 'Refresh rejected' } }),
    { times: 1 },
  )
  await page.goto('/admin/allowances')
  await page.getByRole('button', { name: 'Refresh Alpha account' }).click()
  await expect(page.getByText('Request failed')).toBeVisible()
  const details = await openAllowance(page)
  const reset = details.getByRole('button', { name: 'Reset limits' })
  await expect(reset).toBeDisabled()
  await details.getByRole('button', { name: 'Refresh', exact: true }).click()
  await expect(reset).toBeEnabled()
})

test('localizes the Codex full reset consistently without renaming custom grants', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await mockAllowances(page, [
    {
      ...freshSnapshot,
      resets: {
        remaining: 2,
        grants: [
          { id: 'full', label: 'Full reset', remaining: 1, usable: true },
          { id: 'promo', label: 'Pro 2026', remaining: 1, usable: true },
        ],
      },
    },
  ])
  await page.goto('/admin/providers/provider-alpha?view=allowance')
  const grants = page.getByRole('region', { name: '重置权益' })
  await expect(grants.getByText('Pro 2026')).toBeVisible()
  await expect(grants).not.toContainText('Full reset')
  await grants
    .getByRole('listitem')
    .filter({ hasText: '重置全部额度' })
    .getByRole('button', { name: '重置额度' })
    .click()
  await expect(page.getByRole('alertdialog')).toHaveAccessibleName(/Alpha account.*重置全部额度/)
})

test('confirms a free reset explicitly and leaves ordinary reads non-consuming', async ({ page }) => {
  await page.addInitScript(() => Object.defineProperty(crypto, 'randomUUID', { value: undefined }))
  const snapshot = {
    ...freshSnapshot,
    resets: {
      remaining: 2,
      grants: [{ id: 'grant-1', label: 'Full reset', remaining: 2, expires_at: 1999999999000, usable: true }],
    },
  }
  const posts = await mockAllowances(page, [snapshot])
  const requests: unknown[] = []
  await page.route('**/api/v1/provider-allowances/provider-alpha/reset', async (route) => {
    requests.push(route.request().postDataJSON())
    snapshot.resets.remaining -= 1
    snapshot.resets.grants[0].remaining -= 1
    await route.fulfill({ json: { data: { outcome: 'reset' } } })
  })
  await page.goto('/admin/allowances')
  const provider = page.getByTestId('allowance-provider-provider-alpha')
  const resetCount = provider.getByTestId('allowance-reset-count-provider-alpha')
  await expect(resetCount).toContainText('2')
  expect(requests).toHaveLength(0)
  const details = await openAllowance(page)
  const grants = details.getByRole('region', { name: 'Reset entitlements' })
  await expect(details.getByRole('heading', { level: 3 })).toHaveText([
    'Account allowance',
    'Model allowances',
    'Reset entitlements',
  ])
  await expect(grants.getByText('Full reset')).toBeVisible()
  await grants.getByRole('button', { name: 'Reset limits' }).click()
  const dialog = page.getByRole('alertdialog')
  await expect(dialog).toHaveAccessibleName(/Full reset.*Alpha account/)
  await expect(dialog.getByText(/consumes one free reset entitlement and cannot be undone/)).toBeVisible()
  await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused()
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  expect(requests).toHaveLength(0)
  await expect(grants.getByText('Remaining: 2')).toBeVisible()
  await grants.getByRole('button', { name: 'Reset limits' }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Confirm reset' }).click()
  await expect.poll(() => requests.length).toBe(1)
  expect(requests[0]).toMatchObject({
    grant_id: 'grant-1',
    request_id: expect.stringMatching(/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i),
  })
  await expect(page.getByText('Free reset applied.')).toBeVisible()
  await expect(grants.getByText('Remaining: 1')).toBeVisible()
  await page.goBack()
  await expect(resetCount).toContainText('1')
  expect(posts.every((path) => !path.endsWith('/reset'))).toBeTruthy()
})

test('retains an unresolved request when the server cannot recover its history', async ({ page }) => {
  const snapshot = {
    ...freshSnapshot,
    resets: { remaining: 1, grants: [{ id: 'grant-1', label: 'Weekly reset', remaining: 1, usable: true }] },
  }
  await mockAllowances(page, [snapshot])
  const requests: Array<{ request_id: string; retry: boolean }> = []
  await page.route('**/api/v1/provider-allowances/provider-alpha/reset', async (route) => {
    requests.push(route.request().postDataJSON())
    if (requests.length === 1) await route.abort()
    else
      await route.fulfill({
        status: 409,
        json: { error: 'Unknown request', code: 'PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST' },
      })
  })
  await page.goto('/admin/allowances')
  const details = await openAllowance(page)
  await details.getByRole('button', { name: 'Reset limits' }).click()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Confirm reset' }).click()
  await expect(details.getByRole('button', { name: 'Retry pending reset' })).toBeVisible()
  await details.getByRole('button', { name: 'Retry pending reset' }).click()
  await expect(page.getByRole('alertdialog').getByRole('button', { name: 'Cancel' })).toBeFocused()
  await page.getByRole('alertdialog').getByRole('button', { name: 'Retry pending reset' }).click()
  await expect(page.getByText(/Check the provider's usage page first/)).toBeVisible()
  expect(requests).toHaveLength(2)
  expect(requests[0].retry).toBe(false)
  expect(requests[1]).toMatchObject({ request_id: requests[0].request_id, retry: true })
  await expect(details.getByRole('button', { name: 'Retry pending reset' })).toBeVisible()
})

test('shows the stale reason and blocks reset entitlements', async ({ page }) => {
  const snapshot = {
    ...staleSnapshot,
    resets: { remaining: 1, grants: [{ id: 'grant-stale', label: 'Stale grant', remaining: 1, usable: true }] },
  }
  await mockAllowances(page, [snapshot])
  await page.goto('/admin/allowances')
  const details = await openAllowance(page, 'provider-beta', 'Beta account allowance details')
  await expect(details.getByText('Refresh this provider successfully before resetting.')).toBeVisible()
  await expect(details.getByRole('button', { name: 'Reset limits' })).toBeDisabled()
})

test('keeps the cards, provider details and inline panels usable on a narrow Chinese viewport', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 760 })
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await mockAllowances(page, [freshSnapshot])
  await page.goto('/admin/allowances')

  await expect(page.getByRole('heading', { name: '额度总览' })).toBeVisible()
  await expect(page.getByRole('button', { name: '全部刷新' })).toBeVisible()
  const cards = page.getByRole('list', { name: '额度卡片' })
  await expect(cards.getByText('Alpha account')).toBeVisible()
  const details = await openAllowance(page, 'provider-alpha', 'Alpha account 额度详情')
  await expect(details.getByRole('switch', { name: '每周窗口耗尽时暂停此供应商' })).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(375)
  await page.goBack()

  await page.getByRole('button', { name: '重置时间轴' }).click()
  await expect(page.getByRole('heading', { name: '重置时间轴' })).toBeVisible()
  await page.getByRole('button', { name: '预计耗尽' }).click()
  await expect(page.getByRole('heading', { name: '预计耗尽' })).toBeVisible()
  await expect(page.getByRole('region', { name: '重置时间轴' })).toHaveCount(0)
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  )
  expect(overflow).toBeLessThanOrEqual(0)
})

test('renders unchecked idle providers without firing GET /{id} and populates on manual refresh', async ({ page }) => {
  await mockAllowances(page, [freshSnapshot])
  const gets: string[] = []
  let refreshed = false
  await page.route('**/api/v1/provider-allowances', async (route) => {
    await route.fulfill({
      json: {
        data: routePage([
          {
            provider_id: freshSnapshot.provider_id,
            guard_supported: freshSnapshot.guard_supported,
            suspension: freshSnapshot.suspension,
            provider_name: freshSnapshot.provider_name,
            catalog_provider_id: freshSnapshot.catalog_provider_id,
            channel: freshSnapshot.channel,
            snapshot: refreshed ? freshSnapshot : undefined,
            refreshing: false,
          },
        ]),
      },
    })
  })
  await page.route('**/api/v1/provider-allowances/provider-alpha', async (route) => {
    gets.push(route.request().url())
    await route.fulfill({ json: { data: refreshed ? freshSnapshot : null } })
  })
  await page.route('**/api/v1/provider-allowances/provider-alpha/refresh', async (route) => {
    refreshed = true
    await route.fulfill({ json: { data: freshSnapshot } })
  })

  await page.goto('/admin/allowances')
  const provider = page.getByTestId('allowance-provider-provider-alpha')
  await expect(provider.getByTestId('allowance-unchecked-provider-alpha')).toHaveText('Not checked yet')
  expect(gets).toEqual([])
  await provider.getByRole('button', { name: 'Refresh Alpha account' }).click()
  await expect(provider.getByText('Weekly window', { exact: true })).toBeVisible()
  await expect(provider.getByTestId('allowance-unchecked-provider-alpha')).toHaveCount(0)
})

test('legacy verification fetches a fresh link for every action', async ({ context, page }) => {
  const actionUrl = (token: number) => `https://accounts.example.test/signin/continue?token=${token}`
  const learnMoreUrl = (token: number) => `https://support.example.test/accounts/answer/${token}`
  await context.grantPermissions(['clipboard-read', 'clipboard-write'])
  await context.route('https://accounts.example.test/**', (route) => route.fulfill({ body: 'Verify account' }))
  await context.route('https://support.example.test/**', (route) => route.fulfill({ body: 'Verification help' }))

  const hold = {
    reason: 'verification_required',
    action_url: actionUrl(0),
    held_at: '2026-09-01T12:00:00Z',
    updated_at: '2026-09-01T12:00:00Z',
  }
  const makeSnapshot = (token: number, held = false): AllowanceFixture => ({
    ...(held ? { account_hold: hold } : {}),
    guard_supported: false,
    missing_guarded_keys: [],
    suspension: null,
    provider_id: 'provider-verify',
    provider_name: 'Antigravity Primary',
    catalog_provider_id: 'google-antigravity',
    channel: 'antigravity',
    account_label: 'csp85123@gmail.com',
    status: 'error',
    allowances: [],
    models: [],
    error: {
      category: 'verification_required',
      message: 'Account verification required',
      verification: { kind: 'verify', url: actionUrl(token), learn_more_url: learnMoreUrl(token) },
    },
  })

  const cachedSnapshot = makeSnapshot(0)
  await mockProviders(page, [cachedSnapshot])
  let probes = 0
  let refreshes = 0
  let links = 0
  await page.route('**/api/v1/providers/provider-verify/account-hold/links', async (route) => {
    const token = ++links
    await route.fulfill({ json: { data: { action_url: actionUrl(token), learn_more_url: learnMoreUrl(token) } } })
  })
  await page.route('**/api/v1/provider-allowances**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname
    if (request.method() === 'POST' && path.endsWith('/provider-verify/refresh')) {
      refreshes += 1
      await route.fulfill({ json: { data: makeSnapshot(0, refreshes >= 2) } })
      return
    }
    if (path.endsWith('/provider-verify')) {
      probes += 1
      await route.fulfill({ json: { data: cachedSnapshot } })
      return
    }
    const snapshot = refreshes >= 2 ? makeSnapshot(0, true) : cachedSnapshot
    await route.fulfill({
      json: {
        data: routePage([
          {
            provider_id: snapshot.provider_id,
            guard_supported: snapshot.guard_supported,
            suspension: snapshot.suspension,
            provider_name: snapshot.provider_name,
            catalog_provider_id: snapshot.catalog_provider_id,
            channel: snapshot.channel,
            snapshot,
            refreshing: false,
          },
        ]),
      },
    })
  })

  await page.goto('/admin/allowances')
  const provider = page.getByTestId('allowance-provider-provider-verify')
  await expect(provider.getByText('Verification required', { exact: true })).toBeVisible()
  await expect(provider.getByText('Unavailable', { exact: true })).toHaveCount(0)
  await expect(page.getByTestId('allowance-verification-provider-verify')).toHaveCount(0)

  const details = await openAllowance(page, 'provider-verify', 'Antigravity Primary allowance details')
  const alert = details.getByTestId('allowance-verification-provider-verify')
  await expect(alert).toBeVisible()
  await expect(alert.getByText('Account verification required')).toBeVisible()
  await expect(alert.getByText('csp85123@gmail.com')).toBeVisible()
  await expect(details.getByTestId('allowance-account-provider-verify')).toHaveText('csp85123@gmail.com')

  const linkInput = alert.getByLabel('Verification link', { exact: true })
  await expect(linkInput).toHaveCount(0)
  await expect(alert.locator('a[href*="accounts.example.test"], a[href*="support.example.test"]')).toHaveCount(0)
  const more = alert.getByTestId('account-hold-more')
  await more.click()
  await expect(page.getByText('Copy link', { exact: true })).toBeVisible()
  expect(refreshes).toBe(0)
  expect(probes).toBe(0)
  await page.keyboard.press('Escape')

  await alert.getByTestId('account-hold-refresh').click()
  await expect(linkInput).toHaveCount(0)
  await expect(alert.getByTestId('account-hold-feedback')).toBeVisible()
  expect(context.pages()).toEqual([page])

  const verifyPopupPromise = context.waitForEvent('page')
  await alert.getByTestId('account-hold-action-link').click()
  const verifyPopup = await verifyPopupPromise
  await expect(verifyPopup).toHaveURL(actionUrl(1))
  await verifyPopup.close()

  await more.click()
  await page.getByText('Copy link', { exact: true }).click()
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe(actionUrl(2))

  await more.click()
  await page.getByText('View link', { exact: true }).click()
  await expect(linkInput).toHaveValue(actionUrl(3))
  await expect(linkInput).toHaveAttribute('readonly', '')

  const helpPopupPromise = context.waitForEvent('page')
  await more.click()
  await page.getByText('Learn more', { exact: true }).click()
  const helpPopup = await helpPopupPromise
  await expect(helpPopup).toHaveURL(learnMoreUrl(4))
  await helpPopup.close()
  expect(probes).toBe(0)

  // Only explicit refresh can publish the new hold. Its link is never reused.
  expect(refreshes).toBe(1)
  await alert.getByTestId('account-hold-refresh').click()
  const holdPanel = details.getByTestId('allowance-account-hold-provider-verify')
  await holdPanel.getByTestId('account-hold-more').click()
  await page.getByText('View link', { exact: true }).click()
  await expect(holdPanel.getByLabel('Verification link', { exact: true })).toHaveValue(actionUrl(5))
  expect(context.pages()).toEqual([page])
})

test('legacy appeal retries missing links and request errors, then recovers without navigation', async ({
  context,
  page,
}) => {
  const cachedUrl = 'https://accounts.example.test/appeal?case=cached'
  const freshUrl = 'https://accounts.example.test/appeal?case=fresh'
  const providerId = 'provider-appeal'
  const snapshot = (url?: string): AllowanceFixture => ({
    ...staleSnapshot,
    provider_id: providerId,
    provider_name: 'Appeal Account',
    account_label: 'appeal@example.test',
    error: {
      category: 'verification_required',
      message: 'Account appeal required',
      verification: { kind: 'appeal', url },
    },
  })
  let recovered = false
  const recoveredSnapshot = { ...freshSnapshot, provider_id: providerId, provider_name: 'Appeal Account' }
  await mockProviders(page, [snapshot(cachedUrl)])
  await page.route('**/api/v1/provider-allowances', async (route) => {
    const current = recovered ? recoveredSnapshot : snapshot(cachedUrl)
    await route.fulfill({ json: { data: routePage([{ ...current, snapshot: current, refreshing: false }]) } })
  })
  let links = 0
  await page.route(`**/api/v1/providers/${providerId}/account-hold/links`, async (route) => {
    const url = ++links === 1 ? 'file:///tmp/invalid-appeal-link' : freshUrl
    await route.fulfill({ json: { data: { action_url: url } } })
  })
  let refreshes = 0
  await page.route(`**/api/v1/provider-allowances/${providerId}/refresh`, async (route) => {
    if (++refreshes === 1) {
      await route.fulfill({
        status: 500,
        json: { error: 'failed to refresh provider allowance', code: 'PROVIDER_ALLOWANCE_REFRESH_FAILED' },
      })
      return
    }
    recovered = true
    await route.fulfill({ json: { data: recoveredSnapshot } })
  })

  await page.goto('/admin/allowances')
  const row = page.getByTestId(`allowance-provider-${providerId}`)
  await expect(row.getByText('Stale', { exact: true })).toBeVisible()
  await expect(row.getByRole('list', { name: 'Metered allowances' })).toContainText('Weekly window · requests')
  await expect(page.getByTestId(`allowance-verification-${providerId}`)).toHaveCount(0)

  const details = await openAllowance(page, providerId, 'Appeal Account allowance details')
  const alert = details.getByTestId(`allowance-verification-${providerId}`)
  await expect(alert).toContainText('Showing the last successful result because this refresh failed.')
  await expect(alert.getByText('Account appeal required')).toBeVisible()
  await expect(alert.getByText('appeal@example.test')).toBeVisible()
  await expect(alert.getByTestId('account-hold-action-link')).toHaveAccessibleName('Open appeal link')

  const refresh = alert.getByTestId('account-hold-refresh')
  const more = alert.getByTestId('account-hold-more')
  const feedback = alert.getByTestId('account-hold-feedback')
  const linkInput = alert.getByLabel('Appeal link', { exact: true })
  await more.click()
  await page.getByText('View link', { exact: true }).click()
  await expect(feedback).toBeVisible()
  await expect(linkInput).toHaveCount(0)

  await refresh.click()
  await expect(feedback).toContainText('Provider allowances could not be refreshed.')
  await expect(linkInput).toHaveCount(0)

  await more.click()
  await page.getByText('View link', { exact: true }).click()
  await expect(linkInput).toHaveValue(freshUrl)
  await expect(feedback).toHaveCount(0)

  await refresh.click()
  await expect(alert).toHaveCount(0)
  await expect(details.getByRole('progressbar', { name: 'Weekly window Remaining' })).toBeVisible()
  await expect(details.getByText('Stale', { exact: true })).toHaveCount(0)
  await expect(page).toHaveURL('/admin/providers/provider-appeal?view=allowance')
  expect(context.pages()).toEqual([page])
})

test('verification alert stays readable without overflow on a 320px Chinese viewport and falls back on clipboard denial', async ({
  page,
}) => {
  const longUrl =
    'https://accounts.example.test/signin/continue?plt=AKgnsbtVeryLongVerificationTokenParameterForNarrowViewportCheck0123456789'
  await page.setViewportSize({ width: 320, height: 720 })
  await page.addInitScript(() => {
    localStorage.setItem('stravia-locale', 'zh-CN')
    Object.defineProperty(navigator, 'clipboard', { value: { writeText: () => Promise.reject(new Error('denied')) } })
  })
  await mockAllowances(page, [
    {
      guard_supported: false,
      missing_guarded_keys: [],
      suspension: null,
      provider_id: 'provider-narrow-verify',
      provider_name: 'Google Antigravity',
      catalog_provider_id: 'google-antigravity',
      channel: 'antigravity',
      account_label: 'very-long-account-name-for-verification@example.test',
      status: 'error',
      allowances: [],
      models: [],
      error: {
        category: 'verification_required',
        message: 'Account verification required',
        verification: {
          kind: 'verify',
          url: longUrl,
          learn_more_url: 'https://support.example.test/accounts/answer/40039',
        },
      },
    },
  ])

  await page.goto('/admin/allowances')
  const row = page.getByTestId('allowance-provider-provider-narrow-verify')
  await expect(row.getByText('需要验证', { exact: true })).toBeVisible()
  await expect(page.getByTestId('allowance-verification-provider-narrow-verify')).toHaveCount(0)

  const overflowCollapsed = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  )
  expect(overflowCollapsed).toBeLessThanOrEqual(0)

  const details = await openAllowance(page, 'provider-narrow-verify', 'Google Antigravity 额度详情')
  const alert = details.getByTestId('allowance-verification-provider-narrow-verify')
  await expect(alert.getByText('账号需要身份验证')).toBeVisible()
  await expect(alert.getByText('对应账号')).toBeVisible()
  await expect(alert.getByText('very-long-account-name-for-verification@example.test')).toBeVisible()

  // 复制失败时提示错误并展示本次取得的链接，供手动复制。
  await page.route('**/api/v1/providers/provider-narrow-verify/account-hold/links', (route) =>
    route.fulfill({ json: { data: { action_url: longUrl } } }),
  )
  await alert.getByTestId('account-hold-more').click()
  await page.getByText('复制链接', { exact: true }).click()
  await expect(alert.getByTestId('account-hold-feedback')).toContainText('无法复制到剪贴板。')
  await expect(alert.getByLabel('验证链接', { exact: true })).toHaveValue(longUrl)

  const overflowExpanded = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  )
  expect(overflowExpanded).toBeLessThanOrEqual(0)
})
