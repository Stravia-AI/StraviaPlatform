import { emptyStats } from './stats-fixtures'
import { expect, test } from '@playwright/test'
import { prepareApp, routePage } from './prepare-app'

test.describe('multi-tab state persistence', () => {
  test('connect persists active tab across reload and restores code options on back navigation', async ({ page }) => {
    await prepareApp(page)
    await page.goto('/projects/default/connect')

    await page.getByRole('tab', { name: 'Code', exact: true }).click()
    await expect(page).toHaveURL(/\/connect\?tab=code$/)
    await page.getByRole('tab', { name: 'cURL', exact: true }).click()

    await page.reload()
    await expect(page.getByRole('tab', { name: 'Code', exact: true })).toHaveAttribute('aria-selected', 'true')

    await page.getByRole('tab', { name: 'cURL', exact: true }).click()
    await page.locator('nav a[href="/projects/default/models"]').click()
    await expect(page).toHaveURL(/\/projects\/default\/models$/)

    await page.goBack()
    await expect(page).toHaveURL(/\/connect\?tab=code$/)
    await expect(page.getByRole('tab', { name: 'Code', exact: true })).toHaveAttribute('aria-selected', 'true')
    await expect(page.getByRole('tab', { name: 'cURL', exact: true })).toHaveAttribute('aria-selected', 'true')
  })

  test('vendor plugins persists active tab and search query on back navigation', async ({ page }) => {
    await prepareApp(page)
    await page.route('**/api/v1/vendor-plugins', (route) => route.fulfill({ json: { data: [] } }))
    await page.route('**/api/v1/plugin-marketplace**', (route) =>
      route.fulfill({
        json: {
          data: {
            sources: [],
            entries: [],
            bundled: [],
            refreshing: false,
            update_count: 0,
            auto_updates: [],
            pending_auto_updates: [],
          },
        },
      }),
    )
    await page.goto('/vendor-plugins')

    await page.getByRole('tab', { name: 'Installed', exact: true }).click()
    await expect(page).toHaveURL(/\/vendor-plugins\?tab=installed$/)
    const search = page.getByPlaceholder(/search plugins/i)
    await search.fill('openai')

    await page.getByRole('link', { name: 'Providers', exact: true }).click()
    await expect(page).toHaveURL(/\/providers$/)

    await page.goBack()
    await expect(page).toHaveURL(/\/vendor-plugins\?tab=installed$/)
    await expect(page.getByRole('tab', { name: 'Installed', exact: true })).toHaveAttribute('aria-selected', 'true')
    await expect(page.getByPlaceholder(/search plugins/i)).toHaveValue('openai')
  })

  test('reversible redaction persists rules tab/filter on back navigation and keeps records mounted', async ({
    page,
  }) => {
    await prepareApp(page)
    let discoveryRequests = 0
    await page.route('**/api/v1/settings/reversible_redaction_enabled', (route) =>
      route.fulfill({ json: { data: { revision: 0, setting: { key: 'reversible_redaction_enabled', value: true } } } }),
    )
    await page.route('**/api/v1/reversible-redaction/rules', (route) =>
      route.fulfill({
        json: {
          data: {
            prefilter: 'test',
            filter: '',
            rules: [
              {
                id: 'github-pat',
                name: 'GitHub PAT',
                description: 'Matches GitHub personal access tokens',
                enabled: true,
                target: 'body',
                regex: 'ghp_[A-Za-z0-9]{36}',
                path: null,
                secret_group: 0,
                keywords: ['ghp_'],
                filter: '',
                components: [],
                skip_report: false,
                specificity: 100,
                confidence: 'high',
              },
            ],
          },
        },
      }),
    )
    await page.route('**/api/v1/reversible-redaction/custom-rules', (route) => route.fulfill({ json: { data: [] } }))
    await page.route('**/api/v1/reversible-redaction/discoveries**', (route) => {
      discoveryRequests += 1
      return route.fulfill({ json: { data: { items: [], next_cursor: null } } })
    })

    await page.goto('/reversible-redaction')
    await expect.poll(() => discoveryRequests).toBe(1)

    await page.getByRole('tab', { name: /Current rules/ }).click()
    await expect(page).toHaveURL(/\/reversible-redaction\?tab=rules$/)
    await page.locator('#credential-rule-search').fill('github')

    // 切回 Hit records 再切回 Current rules：HitRecords 保持挂载，不重新拉取首屏列表。
    await page.getByRole('tab', { name: 'Hit records', exact: true }).click()
    await expect(page).toHaveURL(/\/reversible-redaction$/)
    expect(discoveryRequests).toBe(1)

    await page.getByRole('tab', { name: /Current rules/ }).click()
    await expect(page).toHaveURL(/\/reversible-redaction\?tab=rules$/)

    await page.getByRole('link', { name: 'Providers', exact: true }).click()
    await expect(page).toHaveURL(/\/providers$/)

    await page.goBack()
    await expect(page).toHaveURL(/\/reversible-redaction\?tab=rules$/)
    await expect(page.getByRole('tab', { name: /Current rules/ })).toHaveAttribute('aria-selected', 'true')
    await expect(page.locator('#credential-rule-search')).toHaveValue('github')
  })

  test('logs persists active tab across reload and back navigation', async ({ page }) => {
    await prepareApp(page)
    await page.route('**/api/v1/observations/forest**', (route) =>
      route.fulfill({ json: { data: { roots: [], total: 0, next_cursor: null, snapshot_sequence: 1 } } }),
    )
    await page.route('**/api/v1/observations/client-errors**', (route) =>
      route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null, snapshot_sequence: 1 } } }),
    )
    await page.route('**/api/v1/observations/stream**', (route) =>
      route.fulfill({ status: 200, contentType: 'text/event-stream', body: '' }),
    )

    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    await expect(page).toHaveURL(/\/logs\?tab=client-errors$/)

    await page.reload()
    await expect(page.getByRole('tab', { name: 'Client Errors', exact: true })).toHaveAttribute('aria-selected', 'true')

    await page.getByRole('link', { name: 'Providers', exact: true }).click()
    await expect(page).toHaveURL(/\/providers$/)

    await page.goBack()
    await expect(page).toHaveURL(/\/logs\?tab=client-errors$/)
    await expect(page.getByRole('tab', { name: 'Client Errors', exact: true })).toHaveAttribute('aria-selected', 'true')
  })

  test('logs keeps newly selected tab when a same-route sidebar link click resolves after tab change', async ({
    page,
  }) => {
    await prepareApp(page)
    await page.route('**/api/v1/observations/interactions**', (route) =>
      route.fulfill({
        json: {
          data: {
            anchor_at: Date.now(),
            window_index: 0,
            window_start: Date.now() - 900_000,
            window_end: Date.now(),
            roots: [],
            root_total: 0,
            next_cursor: null,
            snapshot_sequence: 1,
          },
        },
      }),
    )
    await page.route('**/api/v1/observations/client-errors**', (route) =>
      route.fulfill({
        json: {
          data: {
            items: [
              {
                request_id: 'rej-race-1',
                id: 'rej-race-1',
                kind: 'rejection',
                type: 'rejected',
                started_at: Date.now(),
                duration_ms: 12,
                api_key_id: null,
                api_key_name: 'Race Key',
                client: null,
                model: 'race-rejected-model',
                model_display_name: null,
                services: [],
                error: {
                  source: 'platform',
                  code: 'model_not_found',
                  message: 'Not found',
                  status_code: 404,
                  upstream_code: null,
                },
                interaction_id: null,
                root_id: null,
                run_id: null,
                debug_status: 'none',
                observation_gap: false,
              },
            ],
            total: 1,
            next_cursor: null,
            snapshot_sequence: 1,
          },
        },
      }),
    )
    await page.route('**/api/v1/observations/events**', (route) =>
      route.fulfill({ status: 200, contentType: 'text/event-stream', body: '' }),
    )

    await page.clock.install()
    await page.goto('/logs')
    await expect(page.getByRole('tab', { name: 'Client Errors', exact: true })).toBeVisible()

    // 在同一帧内先点当前路由侧栏链接，再立即切到 Client Errors：
    // SvelteKit 延迟启动的 link 导航不得覆盖随后发生的页签切换。
    await page.evaluate(() => {
      const link = document.querySelector<HTMLAnchorElement>('a[href="/admin/logs"]')
      const tab = Array.from(document.querySelectorAll<HTMLButtonElement>('[role="tab"]')).find(
        (el) => el.textContent?.trim() === 'Client Errors',
      )
      if (!link || !tab) throw new Error('Expected both the Logs sidebar link and the Client Errors tab')
      link.click()
      tab.click()
    })

    // 推进到 SvelteKit 100ms fallback 之后，确保延迟 link 导航不会把页签拉回 interactions。
    await page.clock.runFor(200)
    await expect(page).toHaveURL(/\/logs\?tab=client-errors$/)
    await expect(page.getByRole('tab', { name: 'Client Errors', exact: true })).toHaveAttribute('aria-selected', 'true')
    await expect(page.locator('table[aria-label="Client Errors"]')).toContainText('race-rejected-model')

    // 之后显式再次点击侧栏 /logs 仍应正常回到默认页签。
    await page.locator('a[href="/admin/logs"]').first().click()
    await expect(page).toHaveURL(/\/logs$/)
    await expect(page.getByRole('tab', { name: 'Interaction Chains', exact: true })).toHaveAttribute(
      'aria-selected',
      'true',
    )
  })

  test('logs remembers filter options and time window across reload and sidebar navigation', async ({ page }) => {
    await prepareApp(page)
    const forestRequests: URL[] = []
    await page.route('**/api/v1/providers', (route) =>
      route.fulfill({
        json: {
          data: routePage([
            {
              id: 'provider-alpha',
              name: 'Alpha Provider',
              vendor: 'openai',
              channel: 'default',
              protocol: 'openai-compatible',
              base_url: 'https://alpha.example/v1',
              proxy_mode: 'none',
              is_enabled: true,
              created_at: '2026-01-01T00:00:00Z',
              updated_at: '2026-01-01T00:00:00Z',
            },
          ]),
        },
      }),
    )
    await page.route('**/api/v1/models', (route) => route.fulfill({ json: { data: routePage([]) } }))
    await page.route('**/api/v1/api-keys', (route) => route.fulfill({ json: { data: { items: [], total: 0 } } }))
    await page.route('**/api/v1/observations/interactions**', (route) => {
      const url = new URL(route.request().url())
      if (url.pathname.endsWith('/observations/interactions')) {
        forestRequests.push(url)
        return route.fulfill({ json: { data: { roots: [], total: 0, next_cursor: null, snapshot_sequence: 1 } } })
      }
      return route.fallback()
    })
    await page.route('**/api/v1/observations/stream**', (route) =>
      route.fulfill({ status: 200, contentType: 'text/event-stream', body: '' }),
    )

    await page.goto('/logs')
    await expect.poll(() => forestRequests.length).toBeGreaterThan(0)

    // Switch time window preset from default 10 minutes to 1 hour.
    const timeRange = page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]')
    await expect(timeRange).toContainText('10 minutes')
    await timeRange.click()
    await page.locator('[data-date-time-range-picker]').getByRole('button', { name: '1 hour', exact: true }).click()
    await expect(timeRange).toContainText('1 hour')

    // Open Filter sheet, clear min rounds slider to All (1), select Status = Completed, apply.
    await page.getByRole('button', { name: /^Filters/ }).click()
    const filterSheet = page.getByRole('dialog')
    await filterSheet.getByRole('button', { name: 'Clear filters', exact: true }).click()
    await filterSheet.locator('#observation-status').click()
    await page.getByRole('option', { name: 'Completed', exact: true }).click()
    await filterSheet.getByRole('button', { name: 'Apply filters', exact: true }).click()

    await expect.poll(() => forestRequests.at(-1)?.searchParams.get('status')).toBe('completed')

    // Reload: remembered time window (1 hour) and filter (status=completed, minRuns=1/all) apply on first request.
    forestRequests.length = 0
    await page.reload()
    await expect.poll(() => forestRequests.length).toBeGreaterThan(0)
    expect(forestRequests[0].searchParams.get('status')).toBe('completed')
    expect(forestRequests[0].searchParams.get('min_runs')).toBeNull()
    await expect(
      page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]'),
    ).toContainText('1 hour')

    // Navigate away via sidebar and return via sidebar: still remembered.
    await page.getByRole('link', { name: 'Providers', exact: true }).click()
    await expect(page).toHaveURL(/\/providers$/)
    forestRequests.length = 0
    await page.getByRole('link', { name: 'Request history', exact: true }).click()
    await expect(page).toHaveURL(/\/logs$/)
    await expect.poll(() => forestRequests.length).toBeGreaterThan(0)
    expect(forestRequests[0].searchParams.get('status')).toBe('completed')
    await expect(
      page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]'),
    ).toContainText('1 hour')
  })

  test('stats remembers time window and table sorting across reload', async ({ page }) => {
    await prepareApp(page)
    const overviewRequests: URL[] = []
    await page.route('**/api/v1/stats/**', async (route) => {
      const url = new URL(route.request().url())
      const endpoint = url.pathname.split('/').at(-1)
      if (endpoint === 'overview') {
        overviewRequests.push(url)
        await route.fulfill({
          json: {
            data: {
              ...emptyStats.overview,
              total_requests: 5,
              terminal_request_count: 5,
              failed_request_count: 0,
              recovered_request_count: 0,
              recovery_known_request_count: 5,
              upstream_request_count: 5,
              upstream_error_count: 0,
              total_input_tokens: 100,
              total_output_tokens: 50,
              total_cache_read_tokens: 0,
              total_cache_write_tokens: 0,
              total_reasoning_tokens: null,
              avg_duration_ms: 100,
              avg_first_token_ms: 30,
              avg_output_tps: 20,
              currency: { kind: 'usd', symbol: '$' },
              actual_cost: { amount: '0.05', known_count: 5, unknown_count: 0 },
            },
          },
        })
      } else if (endpoint === 'providers') {
        await route.fulfill({
          json: {
            data: [
              {
                ...emptyStats.provider,
                provider_id: 'p-a',
                provider: 'Alpha',
                deleted: false,
                upstream_request_count: 2,
                upstream_error_count: 0,
                avg_output_tps: 10,
                currency: { kind: 'usd', symbol: '$' },
                allocated_cost: { amount: '0.01', known_count: 2, unknown_count: 0 },
              },
              {
                ...emptyStats.provider,
                provider_id: 'p-b',
                provider: 'Beta',
                deleted: false,
                upstream_request_count: 3,
                upstream_error_count: 1,
                avg_output_tps: 30,
                currency: { kind: 'usd', symbol: '$' },
                allocated_cost: { amount: '0.04', known_count: 3, unknown_count: 0 },
              },
            ],
          },
        })
      } else {
        await route.fulfill({ json: { data: [] } })
      }
    })

    await page.goto('/stats')
    const timeRange = page
      .getByRole('group', { name: 'Select time range', exact: true })
      .locator('button[aria-expanded]')
    await expect(timeRange).toContainText('Last 24h')
    await timeRange.click()
    await page.locator('[data-date-time-range-picker]').getByRole('button', { name: 'Last 7d', exact: true }).click()
    await expect(timeRange).toContainText('Last 7d')

    // Sort provider table by Requests column.
    const providerTable = page.getByRole('table').first()
    await providerTable.getByRole('columnheader', { name: /Requests/i }).click()
    const sortAfterClick = await providerTable
      .getByRole('columnheader', { name: /Requests/i })
      .getAttribute('aria-sort')
    expect(sortAfterClick).toMatch(/ascending|descending/)

    overviewRequests.length = 0
    await page.reload()
    await expect(
      page.getByRole('group', { name: 'Select time range', exact: true }).locator('button[aria-expanded]'),
    ).toContainText('Last 7d')
    await expect(
      page
        .getByRole('table')
        .first()
        .getByRole('columnheader', { name: /Requests/i }),
    ).toHaveAttribute('aria-sort', sortAfterClick!)
    await expect.poll(() => overviewRequests.length).toBeGreaterThan(0)
    const spanHours =
      (Number(overviewRequests[0].searchParams.get('end_at')) -
        Number(overviewRequests[0].searchParams.get('start_at'))) /
      3_600_000
    expect(spanHours).toBe(168)
  })
})
