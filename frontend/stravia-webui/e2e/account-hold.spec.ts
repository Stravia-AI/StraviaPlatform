import { expect, test, type Page } from '@playwright/test'
import type { Provider, ProviderAccountHold, ProviderAllowanceSnapshot } from '../src/lib/types'
import { prepareApp } from './prepare-app'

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

async function setupHeldApp(page: Page, initialHold: ProviderAccountHold, options?: { locale?: 'en-US' | 'zh-CN' }) {
  let hold: ProviderAccountHold | null = { ...initialHold }
  const resumeRequests: Array<{ providerId: string; force: boolean }> = []
  const providerId = 'provider-held-1'

  await prepareApp(page)
  if (options?.locale) {
    await page.addInitScript((locale) => {
      localStorage.setItem('stravia-locale', locale)
    }, options.locale)
  }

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
    if (request.method() === 'POST' && path === `/providers/${providerId}/account-hold/resume`) {
      const body = request.postDataJSON() as { force?: boolean } | null
      const force = Boolean(body?.force)
      resumeRequests.push({ providerId, force })
      if (force) {
        hold = null
        await route.fulfill({
          json: {
            data: {
              provider_id: providerId,
              status: 'resumed',
              forced: true,
              probe: null,
              account_hold: null,
              message: null,
            },
          },
        })
        return
      }
      // First Verify & Resume probe stays held with a refreshed verification link.
      hold = {
        ...initialHold,
        action_url: 'https://accounts.example.test/signin/continue?plt=refreshed-token',
        updated_at: '2026-12-01T10:15:00Z',
      }
      await route.fulfill({
        json: {
          data: {
            provider_id: providerId,
            status: 'still_held',
            forced: false,
            probe: 'allowance',
            account_hold: hold,
            message: 'Upstream still requires verification.',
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
              url: hold.action_url,
              learn_more_url: hold.learn_more_url,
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

  return { providerId, resumeRequests }
}

test('allowances page unifies account hold with verify-and-resume probe and manual reset confirmation', async ({
  page,
}) => {
  const { providerId, resumeRequests } = await setupHeldApp(page, {
    reason: 'verification_required',
    source_operation: 'infer',
    account_label: 'user@example.test',
    held_at: '2026-12-01T10:00:00Z',
    updated_at: '2026-12-01T10:00:00Z',
  })

  await page.goto('/allowances')
  const row = page.getByTestId(`allowance-provider-${providerId}`)
  const panel = row.getByTestId(`allowance-account-hold-${providerId}`)
  await expect(row.getByTestId('provider-account-hold-badge')).toBeVisible()
  await expect(panel).toBeVisible()
  // No duplicate legacy verification alert when account_hold is active.
  await expect(row.getByTestId(`allowance-verification-${providerId}`)).toHaveCount(0)
  // Missing action_url initially: no external action button yet.
  await expect(panel.getByTestId('account-hold-action-link')).toHaveCount(0)

  // Verify & Resume probes upstream and surfaces refreshed verification URL on still_held.
  await panel.getByTestId('account-hold-verify-resume').click()
  await expect.poll(() => resumeRequests).toEqual([{ providerId, force: false }])
  await expect(panel.getByTestId('account-hold-action-link')).toHaveAttribute(
    'href',
    'https://accounts.example.test/signin/continue?plt=refreshed-token',
  )
  await expect(panel.getByTestId('account-hold-feedback')).toContainText('Upstream still requires verification.')

  // Manual Reset requires confirmation dialog, then clears the hold immediately.
  await panel.getByTestId('account-hold-manual-reset').click()
  await page.getByTestId('account-hold-manual-reset-confirm').click()
  await expect
    .poll(() => resumeRequests)
    .toEqual([
      { providerId, force: false },
      { providerId, force: true },
    ])
  await expect(panel).toHaveCount(0)
  await expect(row.getByTestId('provider-account-hold-badge')).toHaveCount(0)
})

test('providers list and detail pages render account hold status in Chinese and allow manual reset', async ({
  page,
}) => {
  const { providerId, resumeRequests } = await setupHeldApp(
    page,
    {
      reason: 'appeal_required',
      source_operation: 'allowance',
      account_label: 'harinib599@gmail.com',
      action_url: 'https://accounts.example.test/appeal?plt=xyz',
      learn_more_url: 'https://support.example.test/accounts/answer/40039',
      held_at: '2026-12-01T10:00:00Z',
      updated_at: '2026-12-01T10:00:00Z',
    },
    { locale: 'zh-CN' },
  )

  await page.goto('/providers')
  const badge = page.getByTestId('provider-account-hold-badge').first()
  await expect(badge).toBeVisible()
  await expect(badge).toContainText('需要提交申诉')

  await page.goto(`/providers/${providerId}`)
  const panel = page.getByTestId('provider-account-hold-panel')
  await expect(panel).toBeVisible()
  await expect(panel.getByTestId('account-hold-action-link')).toHaveAttribute(
    'href',
    'https://accounts.example.test/appeal?plt=xyz',
  )
  await expect(panel.getByTestId('account-hold-learn-more')).toHaveAttribute(
    'href',
    'https://support.example.test/accounts/answer/40039',
  )

  await panel.getByTestId('account-hold-manual-reset').click()
  await page.getByTestId('account-hold-manual-reset-confirm').click()
  await expect.poll(() => resumeRequests).toEqual([{ providerId, force: true }])
  await expect(panel).toHaveCount(0)
})
