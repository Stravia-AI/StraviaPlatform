import type { Readings, StatsSeries } from '../src/lib/types'
import { emptyStats } from './stats-fixtures'
import { routePage } from './prepare-app'
import { expect, test } from '@playwright/test'
import { prepareApp } from './prepare-app'

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.addInitScript(() =>
    localStorage.setItem('stravia:projects:recent', JSON.stringify({ version: 1, state: ['p1'] })),
  )
})

test('resource history keeps live readings separate, including missing values and failed refreshes', async ({
  page,
}) => {
  const at = Date.now()
  let live = 0
  await page.route('**/api/v1/stats/runtime-resources?**', (route) => {
    const range = new URL(route.request().url()).searchParams.get('range')
    if (range === 'hour' && ++live > 1) return route.fulfill({ status: 503, json: { error: 'offline' } })
    const avg = {
      ...emptyStats.readings,
      host_cpu_percent: range === 'hour' ? 25 : 10,
      service_cpu_percent: null,
      service_memory_bytes: 512 * 1024 ** 2,
    }
    const interval_ms = range === 'month' ? 900000 : range === 'day' ? 60000 : 5000
    const points = [1, 0].map((i) => ({
      at: at - interval_ms * i,
      avg,
      peak: range === 'hour' ? null : { ...avg, host_cpu_percent: range === 'month' ? 82 : 44 },
    }))
    return route.fulfill({
      json: {
        data: {
          info: {
            os: null,
            memory_total_bytes: null,
            data_disk_available_bytes: null,
            hostname: 'edge',
            logical_cpus: 8,
            container: true,
            uptime_secs: 1000,
          },
          version: '1.0',
          current: avg,
          interval_ms,
          sampled_at: at,
          points,
        },
      },
    })
  })
  await page.goto('/admin')
  const resources = page.getByRole('region', { name: 'Runtime resources' })
  await expect(resources).toContainText('edge · Container · 8 cores')
  await expect(resources).toContainText(/CPU\s*25.0%\s*—/)
  await resources.getByRole('button', { name: 'Resource details' }).click()
  const sheet = page.getByRole('dialog')
  await page.setViewportSize({ width: 320, height: 720 })
  const liveTable = sheet.getByRole('region', { name: 'Live readings' })
  await expect(liveTable).toBeVisible()
  expect(await liveTable.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  await sheet.getByRole('radio', { name: 'Last 24h' }).click()
  await expect(sheet).toContainText('Peak 44.0%')
  await sheet.getByRole('radio', { name: 'Last 30d' }).click()
  await expect(sheet).toContainText('Peak 82.0%')
  await expect(sheet.getByRole('region', { name: 'Live readings' })).toContainText('25.0%')
  await page.keyboard.press('Escape')
  await expect(resources).toContainText('Live refresh failed', { timeout: 10000 })
  await expect(resources).toContainText('512 MiB')
})

test('global cost, activity and project ranking cover every project independently of the recent workspace', async ({
  page,
}) => {
  await page.addInitScript(() => localStorage.setItem('stravia-experimental-features', 'true'))
  await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: routePage([]) } }))
  const currency = { kind: 'usd', symbol: '$' }
  const money = (amount: string) => ({ amount, known_count: 1, unknown_count: 0 })
  const projects = Array.from({ length: 9 }, (_, index) => ({
    ...emptyStats.project,
    project_id: 'p' + (index + 1),
    project_name: 'Team ' + (index + 1),
    request_count: index + 1,
    cost: money('1.25'),
    billing: money('9.50'),
    currency,
  }))
  await page.route('**/api/v1/stats/**', async (route) => {
    const url = new URL(route.request().url())
    if (url.searchParams.has('project_ids') || url.searchParams.has('project_id')) return route.fulfill({ status: 400 })
    if (url.pathname.endsWith('/runtime-resources')) return route.fallback()
    const data = url.pathname.endsWith('/projects')
      ? projects
      : url.pathname.endsWith('/series')
        ? [
            {
              ...emptyStats.series,
              bucket_start: Number(url.searchParams.get('start_at')),
              bucket_ms: 900000,
              total_input_tokens: 123,
              total_output_tokens: 4,
              total_cache_read_tokens: 70,
              total_cache_write_tokens: 15,
              request_count: 45,
            },
            {
              ...emptyStats.series,
              bucket_start: Number(url.searchParams.get('start_at')) + 900000,
              bucket_ms: 900000,
              total_input_tokens: null,
              total_output_tokens: null,
              request_count: 0,
            },
          ]
        : url.pathname.endsWith('/overview')
          ? {
              ...emptyStats.overview,
              total_requests: 45,
              failed_request_count: 3,
              total_input_tokens: 123,
              total_output_tokens: 4,
              total_cache_read_tokens: 70,
              total_cache_write_tokens: 15,
              upstream_error_count: 5,
              actual_cost: money('11.25'),
              billing: money('85.50'),
              currency,
            }
          : []
    await route.fulfill({ json: { data } })
  })
  const workers = page.waitForResponse('**/api/v1/workers')
  await page.goto('/admin')
  const main = page.getByRole('main')
  await expect(main).toContainText('$11.25', { timeout: 15000 })
  await expect(main).not.toContainText('$85.50')
  await workers
  await expect(main.getByRole('region', { name: 'Workers' })).toHaveCount(0)
  await expect(main.getByRole('slider', { name: 'Requests' })).toHaveAttribute('aria-valuetext', /Requests: 45$/)
  await main.getByRole('tab', { name: 'Tokens' }).click()
  const tokens = main.getByRole('slider', { name: 'Tokens' })
  await expect(main.getByRole('tabpanel').locator('strong')).toHaveText(['197'])
  await expect(tokens).toHaveAttribute('aria-valuetext', /Token: 197$/)
  await tokens.press('ArrowRight')
  await expect(tokens).toHaveAttribute('aria-valuetext', /Token: 0$/)
  await page.setViewportSize({ width: 320, height: 720 })
  await tokens.hover({ position: { x: 1, y: 40 } })
  await expect(tokens.locator('.hint')).toContainText('Token: 197')
  await expect(tokens.locator('.hint')).toBeInViewport({ ratio: 1 })
  await tokens.press('End')
  await expect(tokens.locator('.hint')).toContainText('Token: 0')
  await expect(tokens.locator('.hint')).toBeInViewport({ ratio: 1 })
  await page.setViewportSize({ width: 1280, height: 720 })
  const ranking = main.getByRole('region', { name: 'Projects by requests' })
  await expect(ranking).toContainText('Top 8 of 9')
  await expect(ranking.getByRole('link').first()).toHaveAttribute('href', '/projects/p9')
  await expect(ranking).not.toContainText('Team 1')
  await ranking.getByRole('button', { name: 'View all 9' }).click()
  await expect(ranking.getByRole('link', { name: 'Team 1' })).toHaveAttribute('href', '/projects/p1')
})

test('subscription-only buckets do not count as request activity', async ({ page }) => {
  await page.route('**/api/v1/stats/series?**', (route) => {
    const start = Number(new URL(route.request().url()).searchParams.get('start_at'))
    const data = [
      {
        ...emptyStats.series,
        bucket_start: start,
        bucket_ms: 900000,
        request_count: 0,
        total_input_tokens: null,
        total_output_tokens: null,
      },
    ]
    return route.fulfill({ json: { data } })
  })
  await page.goto('/admin')
  await expect(page.getByText('No request data.', { exact: true })).toBeVisible()
  await page.getByRole('tab', { name: 'Tokens' }).click()
  await expect(page.getByText('No token data.', { exact: true })).toBeVisible()
})

test('a repeated connection issue keeps each affected provider reachable without duplicating the reason', async ({
  page,
}) => {
  const data = ['East', 'West', 'North'].map((name) => ({
    id: name.toLowerCase(),
    name,
    is_enabled: true,
    credential_status: name === 'North' ? 'valid' : 'invalid',
  }))
  await page.route('**/api/v1/providers', (route) => route.fulfill({ json: { data: routePage(data) } }))
  await page.setViewportSize({ width: 320, height: 700 })
  await page.goto('/admin')
  const issues = page.getByRole('region', { name: 'Provider status' })
  await expect(issues).toContainText('Affected connections: 2')
  await expect(issues.getByText('Credential invalid', { exact: true })).toHaveCount(1)
  await expect(issues).not.toContainText('North')
  await issues.getByText('Credential invalid', { exact: true }).click()
  for (const name of ['East', 'West']) {
    await expect(issues.getByRole('link', { name: new RegExp(name) })).toHaveAttribute(
      'href',
      `/admin/providers/${name.toLowerCase()}?view=connection`,
    )
  }
})

test('the allowance preview links to all providers even when more than five need attention', async ({ page }) => {
  const data = Array.from({ length: 6 }, (_, index) => ({
    provider_id: `p${index}`,
    provider_name: `Provider ${index}`,
    snapshot: {
      status: 'fresh',
      models: [],
      allowances: [
        {
          key: 'credits_balance',
          label: 'Balance',
          kind: 'balance',
          used: index === 1 ? { value: 2, unit: 'currency', currency: 'USD' } : undefined,
          remaining: { value: 4.5, unit: 'currency', currency: 'USD' },
          forecast: { status: 'unknown' },
        },
      ],
    },
  }))
  await page.route('**/api/v1/provider-allowances', (route) => route.fulfill({ json: { data: routePage(data) } }))
  await page.setViewportSize({ width: 320, height: 700 })
  await page.goto('/admin')
  const preview = page.getByRole('region', { name: 'Allowance overview' })
  const rows = preview.getByRole('row').filter({ has: page.getByRole('link') })
  await expect(rows).toHaveCount(5)
  await expect(rows.filter({ hasText: 'Provider 0' })).toContainText('4.50 USD')
  await expect(preview.getByRole('link', { name: /Provider 1/ })).toHaveAccessibleDescription(/Remaining 4.50 USD/)
  expect(await preview.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  // 点击读数而非名称时，也要保留浏览器原生的新标签页操作。
  const value = rows.filter({ hasText: 'Provider 0' }).getByText('4.50 USD', { exact: true })
  for (const [width, button] of [
    [1440, 'middle'],
    [320, 'left'],
  ] as const) {
    await page.setViewportSize({ width, height: 700 })
    await value.scrollIntoViewIfNeeded()
    const box = (await value.boundingBox())!
    const opened = page.context().waitForEvent('page')
    if (button === 'left') await page.keyboard.down('ControlOrMeta')
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2, { button })
    if (button === 'left') await page.keyboard.up('ControlOrMeta')
    const popup = await opened
    expect(popup.url()).toBe(new URL('/admin/providers/p0?view=allowance', page.url()).href)
    await popup.close()
  }
  await preview.getByRole('link', { name: 'View more' }).click()
  await expect(page).toHaveURL('/admin/allowances')
  await expect(page.getByRole('heading', { name: 'Allowance overview' })).toBeVisible()
})

test('resource errors stay independent, recover on retry, and open the affected provider, worker or requests', async ({
  page,
}) => {
  await page.addInitScript(() => {
    localStorage.setItem('stravia-experimental-features', 'true')
    localStorage.setItem(
      'stravia:logs:workspace-v1',
      JSON.stringify({ version: 1, state: { projectFilter: 'p1', clientErrorTypeFilter: 'rejected' } }),
    )
  })
  await page.route('**/api/v1/workers', (route) =>
    route.fulfill({
      json: { data: routePage([{ id: 'edge', name: 'Edge', admin_state: 'active', connection_state: 'offline' }]) },
    }),
  )
  await page.route('**/api/v1/providers', (route) =>
    route.fulfill({
      json: { data: routePage([{ id: 'bad', name: 'Echo', is_enabled: true, credential_status: 'invalid' }]) },
    }),
  )
  let unavailable = true
  await page.route('**/api/v1/provider-allowances', (route) =>
    unavailable
      ? route.fulfill({ status: 503 })
      : route.fulfill({
          json: {
            data: routePage([
              {
                provider_id: 'low',
                provider_name: 'Alpha',
                snapshot: {
                  status: 'fresh',
                  allowances: [
                    {
                      key: 'weekly',
                      label: 'Weekly',
                      kind: 'quota_window',
                      condition: 'tight',
                      used_percent: 90,
                      forecast: { status: 'unknown' },
                    },
                  ],
                  models: [],
                },
              },
              {
                provider_id: 'old',
                provider_name: 'Bravo',
                snapshot: { status: 'stale', allowances: [{ condition: 'normal' }], models: [] },
              },
            ]),
          },
        }),
  )
  let range: URLSearchParams
  await page.route('**/api/v1/stats/overview**', (route) => {
    range = new URL(route.request().url()).searchParams
    return route.fulfill({
      json: { data: { ...emptyStats.overview, total_requests: 9, failed_request_count: 3, upstream_error_count: 5 } },
    })
  })
  await page.route('**/api/v1/observations/client-errors**', (route) =>
    route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null, snapshot_sequence: 0 } } }),
  )
  await page.goto('/admin')
  const main = page.getByRole('main')
  const allowances = main.getByRole('region', { name: 'Allowance overview' })
  await expect(allowances).toContainText('Unavailable', { timeout: 15000 })
  await expect(main.getByRole('link', { name: /Edge.*Offline/ })).toHaveAttribute('href', '/admin/workers/edge')
  await main.getByText('Credential invalid', { exact: true }).click()
  await expect(main.getByRole('link', { name: /Echo.*Credential invalid/ })).toHaveAttribute(
    'href',
    '/admin/providers/bad?view=connection',
  )
  unavailable = false
  await allowances.getByRole('button', { name: 'Retry' }).click()
  await expect(allowances.getByRole('link', { name: /Alpha.*Tight/ })).toHaveAttribute(
    'href',
    '/admin/providers/low?view=allowance',
  )
  await expect(allowances.getByRole('link', { name: /Bravo.*Stale/ })).toHaveAttribute(
    'href',
    '/admin/providers/old?view=allowance',
  )
  await expect(allowances).not.toContainText('Normal')
  await expect(main.getByRole('link', { name: /Upstream errors.*5/ })).toHaveAttribute('href', /tab=upstream-errors/)
  const request = page.waitForRequest('**/api/v1/observations/client-errors?**')
  await main.getByRole('link', { name: /Failed requests.*3/ }).click()
  const query = new URL((await request).url()).searchParams
  expect(query.get('project_id')).toBeNull()
  expect(query.get('type')).toBe('failed')
  expect(query.get('start_at')).toBe(range!.get('start_at'))
  expect(query.get('end_at')).toBe(range!.get('end_at'))
})

test('invalid project and resource responses stay isolated and do not expose diagnostics', async ({ page }) => {
  const errors: string[] = []
  page.on('pageerror', (error) => errors.push(error.message))
  await page.route('**/api/v1/stats/projects**', (route) => route.fulfill({ json: { data: { request_count: 3 } } }))
  await page.route('**/api/v1/stats/runtime-resources**', (route) =>
    route.fulfill({ contentType: 'application/json', body: 'private-diagnostic' }),
  )
  await page.goto('/admin')
  await expect(page.getByRole('region', { name: 'Projects by requests' })).toContainText('Request failed')
  await expect(page.getByRole('region', { name: 'Runtime resources' }).getByRole('alert')).toContainText(
    'Request failed',
  )
  await expect(page.locator('body')).not.toContainText('private-diagnostic')
  expect(errors).toEqual([])
})

test('resource detail sheet adapts Y-axis left padding for wide memory, rate and Chinese token labels without clipping', async ({
  page,
}) => {
  const preferences = new Map([
    [
      'playwright-admin',
      {
        theme: null,
        palette: null,
        locale: 'zh-CN',
        number_scale: 'chinese',
        experimental: null,
        background: null,
        custom: null,
        image: null,
      },
    ],
  ])
  await prepareApp(page, { preferences })
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  const at = Date.now()
  const avg = {
    ...emptyStats.readings,
    host_cpu_percent: 45,
    service_cpu_percent: 22,
    host_memory_bytes: 12.5 * 1024 ** 3,
    service_memory_bytes: 4.5 * 1024 ** 3,
    host_read_bps: 102.4 * 1000 ** 2,
    host_write_bps: 48 * 1000 ** 2,
    service_read_bps: 32 * 1000 ** 2,
    service_write_bps: 18 * 1000 ** 2,
    host_rx_bps: 99.9 * 1000 ** 2,
    host_tx_bps: 32 * 1000 ** 2,
  } satisfies Readings
  const interval_ms = 5000
  const points = [2, 1, 0].map((i) => ({ at: at - interval_ms * i, avg, peak: null }))
  await page.route('**/api/v1/stats/runtime-resources?**', (route) =>
    route.fulfill({
      json: {
        data: {
          info: {
            os: 'Linux',
            memory_total_bytes: 32 * 1024 ** 3,
            data_disk_available_bytes: 100 * 1024 ** 3,
            hostname: 'edge',
            logical_cpus: 8,
            container: true,
            uptime_secs: 1000,
          },
          version: '1.0',
          current: avg,
          interval_ms,
          sampled_at: at,
          points,
        },
      },
    }),
  )
  await page.route('**/api/v1/stats/series?**', (route) => {
    const url = new URL(route.request().url())
    const start = Number(url.searchParams.get('start_at'))
    const bucketMs = Number(url.searchParams.get('bucket')) * 1000
    const row = {
      ...emptyStats.series,
      bucket_start: start,
      bucket_ms: bucketMs,
      request_count: 10,
      total_input_tokens: 4_500_000_000_000_000,
      total_output_tokens: 0,
      avg_duration_ms: 1800,
      avg_first_token_ms: 1200,
      avg_output_tps: 42,
    } satisfies StatsSeries
    return route.fulfill({ json: { data: [row] } })
  })
  await page.setViewportSize({ width: 1280, height: 900 })
  await page.goto('/admin')
  const resources = page.getByRole('region', { name: '运行资源' })
  await resources.getByRole('button', { name: '资源详情' }).click()
  const sheet = page.getByRole('dialog')
  await expect(sheet).toBeVisible()

  // Section 2（CPU/内存/磁盘读取/磁盘写入/网络 I/O）与 Section 3（请求量/Token/首字延迟）共 8 张趋势图，
  // 显式等齐全部 8 张图及延迟/中文宽刻度就绪后再测几何，避免抢在 Section 3 离开 Skeleton 前读取。
  const expectedChartLabels = [
    'CPU',
    '内存',
    '磁盘读取',
    '磁盘写入',
    '网络 I/O',
    '请求量',
    'Token',
    '首字延迟',
  ] as const
  const sliders = sheet.locator('[role="slider"]')
  await expect(sliders).toHaveCount(expectedChartLabels.length)
  for (const chartLabel of expectedChartLabels) {
    await expect(
      sheet.getByRole('slider', { name: chartLabel, exact: true }).locator('svg text[text-anchor="end"]').first(),
    ).toBeVisible()
  }
  await page.evaluate(() => document.fonts.ready)

  const charts = await sheet.evaluate((dialogEl) => {
    const dialogRect = dialogEl.getBoundingClientRect()
    return Array.from(dialogEl.querySelectorAll<HTMLElement>('[role="slider"]')).map((slider) => {
      const svg = slider.querySelector<SVGSVGElement>('svg')!
      const svgRect = svg.getBoundingClientRect()
      const yTicks = Array.from(svg.querySelectorAll<SVGTextElement>('text[text-anchor="end"]'))
        // 排除 X 轴最右侧（y 靠近 svg 底部）的刻度标签，仅保留 Y 轴刻度。
        .filter((node) => Number(node.getAttribute('y')) < Number(svg.getAttribute('height')) - 14)
        .map((node) => {
          const box = node.getBoundingClientRect()
          return { text: node.textContent?.trim() ?? '', left: box.left, right: box.right }
        })
      return {
        label: slider.getAttribute('aria-label') ?? '',
        dialogLeft: dialogRect.left,
        svgLeft: svgRect.left,
        yTicks,
      }
    })
  })

  expect(charts.map((chart) => chart.label)).toEqual([...expectedChartLabels])
  const ticksByLabel = new Map(charts.map((chart) => [chart.label, chart.yTicks.map((tick) => tick.text)]))
  expect(ticksByLabel.get('内存')?.some((label) => /GiB$/.test(label))).toBe(true)
  expect(ticksByLabel.get('磁盘读取')?.some((label) => /MB\/s$/.test(label))).toBe(true)
  expect(ticksByLabel.get('磁盘写入')?.some((label) => /MB\/s$/.test(label))).toBe(true)
  expect(ticksByLabel.get('网络 I/O')?.some((label) => /MB\/s$/.test(label))).toBe(true)
  expect(ticksByLabel.get('Token')?.some((label) => /万亿$/.test(label))).toBe(true)
  expect(ticksByLabel.get('首字延迟')?.some((label) => /ms$|s$/.test(label))).toBe(true)

  for (const chart of charts) {
    expect(chart.yTicks.length, chart.label).toBeGreaterThanOrEqual(2)
    for (const tick of chart.yTicks) {
      expect(tick.left, `${chart.label}: ${tick.text}`).toBeGreaterThanOrEqual(chart.svgLeft - 0.5)
      expect(tick.left, `${chart.label}: ${tick.text}`).toBeGreaterThanOrEqual(chart.dialogLeft - 0.5)
    }
  }
})
