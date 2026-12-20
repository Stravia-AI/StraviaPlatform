import { expect, test, type Locator, type Page } from '@playwright/test'
import type { Provider, ProviderAccountHold, ProviderAllowanceSnapshot } from '../src/lib/types'
import { installDesktop, prepareApp } from './prepare-app'

function makeProvider(id: string, name: string, accountHold: ProviderAccountHold | null): Provider {
  return {
    id,
    name,
    vendor: 'openai-codex',
    protocol: 'open-responses',
    base_url: 'https://chatgpt.com/backend-api/codex',
    proxy_mode: 'none',
    preset_key: 'openai-codex',
    channel: 'codex',
    oauth_status: 'connected',
    is_enabled: true,
    credential_status: 'ok',
    allowance_suspension: null,
    account_hold: accountHold,
    cost_plan: null,
    model_inventory: { total: 4, available: 4, route_purposes: ['inference'], in_progress: false, last_check: null },
    created_at: '2026-12-01T08:00:00Z',
    updated_at: '2026-12-01T08:00:00Z',
  }
}

const verificationHold: ProviderAccountHold = {
  reason: 'verification_required',
  source_operation: 'infer',
  account_label: 'user@example.test',
  held_at: '2026-12-01T10:00:00Z',
  updated_at: '2026-12-01T10:00:00Z',
}

type ProbeOutcome =
  { status: 'still_held'; actionUrl?: string; learnMoreUrl?: string } | { status: 'resumed' | 'not_held' }

function accountUrl(baseURL: string | undefined, path: string): string {
  return new URL(`/__e2e/account-hold/${path}`, baseURL).href
}

async function expectPopup(page: Page, action: Locator, url: string): Promise<void> {
  const [popup] = await Promise.all([page.waitForEvent('popup'), action.click()])
  await expect(popup).toHaveURL(url)
  await popup.close()
}

async function setupHeldApp(page: Page, initialHold: ProviderAccountHold, probes: ProbeOutcome[], locale?: 'zh-CN') {
  let hold: ProviderAccountHold | null = initialHold
  let nextProbe = 0
  const resumeRequests: boolean[] = []
  const linkRequests: string[] = []
  const visitedUrls: string[] = []
  const providerId = 'provider-held-1'

  await prepareApp(page)
  if (locale) {
    await page.addInitScript((locale) => localStorage.setItem('stravia-locale', locale), locale)
  }

  // The browser context also intercepts the first network request in a new popup.
  await page.context().route('**/__e2e/account-hold/**', async (route) => {
    visitedUrls.push(route.request().url())
    await route.fulfill({ contentType: 'text/html', body: '<title>Account action fixture</title>' })
  })

  await page.route('**/api/v1/providers**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')

    if (request.method() === 'GET' && path === '/providers') {
      await route.fulfill({ json: { data: [makeProvider(providerId, 'Antigravity Primary', hold)] } })
      return
    }
    if (request.method() === 'GET' && path === `/providers/${providerId}`) {
      await route.fulfill({ json: { data: makeProvider(providerId, 'Antigravity Primary', hold) } })
      return
    }
    if (request.method() === 'GET' && path === `/providers/${providerId}/models/sync-state`) {
      await route.fulfill({ json: { data: { provider_id: providerId, last_check: null } } })
      return
    }
    if (request.method() === 'POST' && path === `/providers/${providerId}/account-hold/links`) {
      linkRequests.push(path)
      const outcome = probes[nextProbe++]
      if (outcome?.status !== 'still_held') {
        await route.fulfill({ status: 500, json: { error: 'Unexpected link request' } })
        return
      }
      await route.fulfill({ json: { data: { action_url: outcome.actionUrl, learn_more_url: outcome.learnMoreUrl } } })
      return
    }
    if (request.method() === 'POST' && path === `/providers/${providerId}/account-hold/resume`) {
      const body = request.postDataJSON() as { force?: boolean } | null
      const force = Boolean(body?.force)
      resumeRequests.push(force)
      const outcome = force ? ({ status: 'resumed' } as const) : probes[nextProbe++]
      if (!outcome) {
        await route.fulfill({ status: 500, json: { error: { message: 'Unexpected account hold probe' } } })
        return
      }
      hold =
        outcome.status === 'still_held'
          ? {
              ...initialHold,
              action_url: outcome.actionUrl,
              learn_more_url: outcome.learnMoreUrl,
              updated_at: '2026-12-01T10:15:00Z',
            }
          : null
      await route.fulfill({
        json: {
          data: {
            provider_id: providerId,
            status: outcome.status,
            forced: force,
            probe: force || outcome.status === 'not_held' ? null : 'allowance',
            account_hold: hold,
            message: hold?.reason === 'verification_required' ? 'Upstream still requires verification.' : null,
          },
        },
      })
      return
    }
    await route.fallback()
  })

  await page.route('**/api/v1/provider-allowances**', async (route) => {
    const request = route.request()
    const path = new URL(request.url()).pathname.replace('/api/v1', '')
    const snapshot: ProviderAllowanceSnapshot = hold
      ? {
          guard_supported: false,
          missing_guarded_keys: [],
          suspension: null,
          account_hold: hold,
          provider_id: providerId,
          provider_name: 'Antigravity Primary',
          catalog_provider_id: 'openai-codex',
          channel: 'codex',
          account_label: hold.account_label,
          status: 'error',
          allowances: [],
          models: [],
          error: {
            category: 'verification_required',
            message: 'Account verification required',
            verification: {
              kind: hold.reason === 'appeal_required' ? 'appeal' : 'verify',
              // The last allowance snapshot can still contain an expired challenge.
              url: initialHold.action_url,
              learn_more_url: initialHold.learn_more_url,
            },
          },
        }
      : {
          guard_supported: false,
          missing_guarded_keys: [],
          suspension: null,
          account_hold: null,
          provider_id: providerId,
          provider_name: 'Antigravity Primary',
          catalog_provider_id: 'openai-codex',
          channel: 'codex',
          account_label: 'user@example.test',
          status: 'fresh',
          allowances: [],
          models: [],
          fetched_at: '2026-12-01T10:20:00Z',
        }

    if (path === '/provider-allowances') {
      await route.fulfill({
        json: {
          data: [
            {
              guard_supported: false,
              suspension: null,
              account_hold: hold,
              provider_id: providerId,
              provider_name: 'Antigravity Primary',
              catalog_provider_id: 'openai-codex',
              channel: 'codex',
              snapshot,
              refreshing: false,
            },
          ],
        },
      })
      return
    }
    if (path === `/provider-allowances/${providerId}`) {
      await route.fulfill({ json: { data: snapshot } })
      return
    }
    await route.fallback()
  })

  return { providerId, resumeRequests, linkRequests, visitedUrls }
}

test('verification actions open on the provider allowance tab and fetch a fresh link only on click', async ({
  page,
  baseURL,
}) => {
  const [viewUrl, refreshUrl, copyUrl, firstOpenUrl, secondOpenUrl] = [
    'view',
    'refresh',
    'copy',
    'first-open',
    'second-open',
  ].map((token) => accountUrl(baseURL, `verify?token=${token}`))
  const { providerId, resumeRequests, linkRequests, visitedUrls } = await setupHeldApp(
    page,
    { ...verificationHold, action_url: accountUrl(baseURL, 'verify?token=expired') },
    [viewUrl, refreshUrl, copyUrl, firstOpenUrl, secondOpenUrl].map((actionUrl) => ({
      status: 'still_held',
      actionUrl,
    })),
  )
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write'])

  const allowancesUrl = new URL('/admin/allowances', baseURL).href
  let popupCount = 0
  page.on('popup', () => (popupCount += 1))
  await page.goto(allowancesUrl)
  const card = page.getByTestId(`allowance-provider-${providerId}`)
  const badge = card.getByTestId('provider-account-hold-badge')
  const panel = page.getByTestId(`allowance-account-hold-${providerId}`)
  const action = panel.getByTestId('account-hold-action-link')
  const refresh = panel.getByTestId('account-hold-refresh')
  const linkField = panel.getByRole('textbox', { name: 'Verification link', exact: true })
  await expect(badge).toBeVisible()
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(panel).toHaveCount(0)
  await expect(page.getByTestId(`allowance-verification-${providerId}`)).toHaveCount(0)
  expect(resumeRequests).toEqual([])
  expect(visitedUrls).toEqual([])

  await badge.click()
  await expect(page).toHaveURL(`/admin/providers/${providerId}?view=allowance`)
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(panel).toBeVisible()
  await expect(action).toHaveAccessibleName('Open verification')
  await expect(refresh).toHaveAccessibleName('Refresh')
  await expect(linkField).toHaveCount(0)
  expect(resumeRequests).toEqual([])

  await panel.getByTestId('account-hold-more').click()
  await page.getByRole('menu').getByRole('menuitem', { name: 'View link', exact: true }).click()
  await expect(linkField).toHaveValue(viewUrl)
  expect(resumeRequests).toEqual([])

  // Refresh checks account status without populating the dynamic link input.
  await refresh.click()
  await expect(linkField).toHaveCount(0)
  await expect(panel.getByTestId('account-hold-feedback')).toContainText('Upstream still requires verification.')
  await expect(page).toHaveURL(`/admin/providers/${providerId}?view=allowance`)
  expect(popupCount).toBe(0)
  expect(visitedUrls).toEqual([])
  expect(resumeRequests).toEqual([false])

  await panel.getByTestId('account-hold-more').click()
  await page.getByRole('menu').getByRole('menuitem', { name: 'Copy link', exact: true }).click()
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe(copyUrl)
  expect(resumeRequests).toEqual([false])

  await expectPopup(page, action, firstOpenUrl)
  await expectPopup(page, action, secondOpenUrl)
  expect(visitedUrls).toEqual([firstOpenUrl, secondOpenUrl])
  expect(resumeRequests).toEqual([false])
  expect(linkRequests).toHaveLength(4)

  await page.goBack()
  await expect(page).toHaveURL(allowancesUrl)
  await expect(badge).toBeVisible()
  await expect(panel).toHaveCount(0)
})

test('appeal popup shows progress during the probe, closes on failure and navigates on retry', async ({
  page,
  baseURL,
}) => {
  const freshUrl = accountUrl(baseURL, 'appeal?token=fresh')
  const { providerId, visitedUrls } = await setupHeldApp(
    page,
    { ...verificationHold, reason: 'appeal_required' },
    [{ status: 'still_held', actionUrl: freshUrl }],
    'zh-CN',
  )
  const gate = Promise.withResolvers<void>()
  await page.route(
    `**/api/v1/providers/${providerId}/account-hold/links`,
    async (route) => {
      await gate.promise
      await route.fulfill({ status: 503, json: { error: 'Probe unavailable' } })
    },
    { times: 1 },
  )
  await page.goto(`/admin/providers/${providerId}?view=allowance`)
  const action = page.getByRole('button', { name: '打开申诉页面' })
  const [popup] = await Promise.all([page.waitForEvent('popup'), action.click()])
  try {
    await expect(popup).toHaveTitle('打开申诉页面')
    await expect(popup.getByText('正在加载')).toBeVisible()
    expect(await popup.evaluate(() => window.opener === null)).toBe(true)
    await expect(page.getByTestId('account-hold-refresh')).toBeDisabled()
  } finally {
    gate.resolve()
  }
  await expect.poll(() => popup.isClosed()).toBe(true)
  await expect(page.getByTestId('account-hold-feedback')).toContainText('Probe unavailable')
  await expectPopup(page, action, freshUrl)
  expect(visitedUrls).toEqual([freshUrl])
})

test('missing links endpoint never falls back to resume or the retained appeal link', async ({ page, baseURL }) => {
  const { providerId, resumeRequests, visitedUrls } = await setupHeldApp(
    page,
    { ...verificationHold, reason: 'appeal_required', action_url: accountUrl(baseURL, 'appeal?token=old') },
    [{ status: 'resumed' }],
  )
  await page.route(`**/api/v1/providers/${providerId}/account-hold/links`, (route) =>
    route.fulfill({ status: 404, json: { error: 'Endpoint unavailable' } }),
  )
  await page.goto(`/admin/providers/${providerId}?view=allowance`)
  await page.getByTestId('account-hold-action-link').click()
  await expect(page.getByTestId('account-hold-feedback')).toContainText('Endpoint unavailable')
  await expect.poll(() => page.context().pages().length).toBe(1)
  await expect(page.getByTestId('account-hold-action-link')).toBeEnabled()
  expect(resumeRequests).toEqual([])
  expect(visitedUrls).toEqual([])
})

test('desktop opener failure offers only the new appeal link without creating a popup', async ({ page, baseURL }) => {
  const freshUrl = accountUrl(baseURL, 'appeal?token=desktop')
  const { providerId, resumeRequests } = await setupHeldApp(page, { ...verificationHold, reason: 'appeal_required' }, [
    { status: 'still_held', actionUrl: freshUrl },
  ])
  await installDesktop(page, {
    state: { status: 'ready', stage: 'desktop', progress: null, error: null, warnings: [], previousFailure: false },
    failing: ['plugin:opener|open_url'],
  })
  await page.route('**/api/v1/auth/state', (route) =>
    route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
  )
  let popups = 0
  page.on('popup', () => (popups += 1))
  await page.goto(`/admin/providers/${providerId}?view=allowance`)
  await page.getByTestId('account-hold-action-link').click()
  await expect(page.getByTestId('account-hold-feedback')).toContainText('Copy or open it manually')
  await expect(page.getByLabel('Appeal link', { exact: true })).toHaveValue(freshUrl)
  expect(await page.evaluate(() => Reflect.get(window, '__desktopCalls') as string[])).toContain(
    'plugin:opener|open_url',
  )
  expect(popups).toBe(0)
  expect(resumeRequests).toEqual([])
})

test('blocked appeal popup exposes only the fresh link with manual opening instructions', async ({ page, baseURL }) => {
  const freshUrl = accountUrl(baseURL, 'appeal?token=fresh')
  const { providerId, visitedUrls } = await setupHeldApp(
    page,
    { ...verificationHold, reason: 'appeal_required', action_url: accountUrl(baseURL, 'appeal?token=old') },
    [{ status: 'still_held', actionUrl: freshUrl }],
  )
  await page.addInitScript(() => {
    window.open = () => null
  })
  await page.goto(`/admin/providers/${providerId}?view=allowance`)
  await page.getByTestId('account-hold-action-link').click()
  await expect(page.getByTestId('account-hold-feedback')).toContainText('Copy or open it manually')
  await expect(page.getByLabel('Appeal link', { exact: true })).toHaveValue(freshUrl)
  expect(visitedUrls).toEqual([])
  expect(page.context().pages()).toEqual([page])
})

test('missing or unsafe probe links never reuse a stored or previously refreshed verification link', async ({
  page,
  baseURL,
}) => {
  const viewedUrl = accountUrl(baseURL, 'verify?token=viewed')
  const unsafeUrl = new URL(accountUrl(baseURL, 'verify?token=unsafe'))
  unsafeUrl.username = 'unexpected'
  const { providerId, resumeRequests, linkRequests, visitedUrls } = await setupHeldApp(
    page,
    { ...verificationHold, action_url: accountUrl(baseURL, 'verify?token=expired') },
    [
      { status: 'still_held', actionUrl: viewedUrl },
      { status: 'still_held', actionUrl: unsafeUrl.href },
      { status: 'still_held' },
    ],
  )

  const allowancesUrl = new URL('/admin/allowances', baseURL).href
  await page.goto(allowancesUrl)
  const card = page.getByTestId(`allowance-provider-${providerId}`)
  await card.getByTestId('provider-account-hold-badge').click()
  const panel = page.getByTestId(`allowance-account-hold-${providerId}`)
  const action = panel.getByTestId('account-hold-action-link')
  const feedback = panel.getByTestId('account-hold-feedback')
  const linkField = panel.getByRole('textbox', { name: 'Verification link', exact: true })
  await panel.getByTestId('account-hold-more').click()
  await page.getByRole('menu').getByRole('menuitem', { name: 'View link', exact: true }).click()
  await expect(linkField).toHaveValue(viewedUrl)

  for (const probeCount of [2, 3]) {
    await action.click()
    await expect.poll(() => linkRequests.length).toBe(probeCount)
    await expect(feedback).toContainText('The provider did not return a new link.')
    await expect(action).toBeEnabled()
    await expect(linkField).toHaveCount(0)
    await expect.poll(() => page.context().pages().length).toBe(1)
    await expect(page).toHaveURL(`/admin/providers/${providerId}?view=allowance`)
    expect(visitedUrls).toEqual([])
  }
  expect(resumeRequests).toEqual([])
})

for (const status of ['resumed', 'not_held'] as const) {
  test(`explicit refresh clears a ${status} verification hold without navigating a popup`, async ({
    page,
    baseURL,
  }) => {
    const { providerId, resumeRequests, visitedUrls } = await setupHeldApp(
      page,
      { ...verificationHold, action_url: accountUrl(baseURL, 'verify?token=expired') },
      [{ status }],
    )

    const allowancesUrl = new URL('/admin/allowances', baseURL).href
    await page.goto(allowancesUrl)
    const card = page.getByTestId(`allowance-provider-${providerId}`)
    const badge = card.getByTestId('provider-account-hold-badge')
    const panel = page.getByTestId(`allowance-account-hold-${providerId}`)
    await expect(badge).toBeVisible()
    await badge.click()
    await panel.getByTestId('account-hold-refresh').click()
    await expect(panel).toHaveCount(0)
    await expect(page.getByTestId('provider-account-hold-badge')).toHaveCount(0)
    await expect.poll(() => page.context().pages().length).toBe(1)
    await expect(page).toHaveURL(`/admin/providers/${providerId}?view=allowance`)
    expect(resumeRequests).toEqual([false])
    expect(visitedUrls).toEqual([])
  })
}

test('Chinese provider detail supports collapsing the panel, opens fresh appeal/help links, and confirms manual reset', async ({
  page,
  baseURL,
}) => {
  const freshAppealUrl = accountUrl(baseURL, 'appeal?token=fresh')
  const freshHelpUrl = accountUrl(baseURL, 'help?token=fresh')
  const { providerId, resumeRequests, visitedUrls } = await setupHeldApp(
    page,
    {
      ...verificationHold,
      reason: 'appeal_required',
      source_operation: 'allowance',
      action_url: accountUrl(baseURL, 'appeal?token=expired'),
      learn_more_url: accountUrl(baseURL, 'help?token=expired'),
    },
    [
      { status: 'still_held', actionUrl: freshAppealUrl, learnMoreUrl: accountUrl(baseURL, 'help?token=first-probe') },
      { status: 'still_held', learnMoreUrl: freshHelpUrl },
      { status: 'still_held' },
    ],
    'zh-CN',
  )

  await page.goto('/providers')
  await expect(page.getByRole('button', { name: '需要提交申诉', exact: true })).toBeVisible()

  await page.goto(`/providers/${providerId}`)
  const panel = page.getByTestId('provider-account-hold-panel')
  const toggle = panel.getByTestId('account-hold-toggle')
  const action = panel.getByTestId('account-hold-action-link')
  const more = panel.getByTestId('account-hold-more')
  const menu = page.getByRole('menu')
  await expect(action).toHaveAccessibleName('打开申诉页面')
  await expect(panel.getByTestId('account-hold-refresh')).toHaveAccessibleName('刷新')
  expect(resumeRequests).toEqual([])

  // Panel can be collapsed and re-expanded without triggering upstream probes.
  await toggle.click()
  await expect(toggle).toHaveAttribute('aria-expanded', 'false')
  await expect(action).toHaveCount(0)
  await toggle.click()
  await expect(toggle).toHaveAttribute('aria-expanded', 'true')
  await expect(action).toBeVisible()
  expect(resumeRequests).toEqual([])

  await expectPopup(page, action, freshAppealUrl)
  await more.click()
  await expectPopup(page, menu.getByRole('menuitem', { name: '了解原因', exact: true }), freshHelpUrl)
  expect(visitedUrls).toEqual([freshAppealUrl, freshHelpUrl])
  expect(resumeRequests).toEqual([])
  await expect(panel).toContainText('打开申诉页面不会解除挂起')
  await panel.getByTestId('account-hold-refresh').click()
  await expect(panel.getByTestId('account-hold-feedback')).toContainText('无法确认限制是否已解除，路由继续暂停')
  expect(resumeRequests).toEqual([false])

  const reset = menu.getByTestId('account-hold-manual-reset')
  const dialog = page.getByRole('alertdialog')
  await more.click()
  await expect(reset).toHaveAccessibleName('手动复位')
  await reset.click()
  await dialog.getByRole('button', { name: '取消', exact: true }).click()
  await expect(dialog).toHaveCount(0)
  await expect(panel).toBeVisible()
  expect(resumeRequests).toEqual([false])

  await more.click()
  await reset.click()
  const confirm = dialog.getByTestId('account-hold-manual-reset-confirm')
  await expect(confirm).toHaveAccessibleName('立即复位')
  await confirm.click()
  await expect(dialog).toHaveCount(0)
  await expect(panel).toHaveCount(0)
  expect(resumeRequests).toEqual([false, true])
})
