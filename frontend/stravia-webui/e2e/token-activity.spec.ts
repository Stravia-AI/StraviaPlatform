import { emptyStats } from './stats-fixtures'
import { expect, test, type Page } from '@playwright/test'

import { prepareApp } from './prepare-app'

const QUARTER = 900_000
const HOUR = 3_600_000
const END = Date.UTC(2026, 8, 17, 8, 15)
const PEAK = END - 9 * HOUR
const UNKNOWN = END - 2 * QUARTER
const MISSING = END - 3 * QUARTER
const CURRENCY = { kind: 'usd' as const, symbol: '$' }
const emptyMoney = { amount: '0', known_count: 0, unknown_count: 0 }

test.use({ timezoneId: 'UTC' })

async function stubStats(page: Page, actualCost?: { amount: string; known_count: number; unknown_count: number }) {
  await page.clock.setFixedTime(END - 8 * 60_000)
  const requests: URL[] = []
  await page.route('**/api/v1/stats/**', async (route) => {
    const url = new URL(route.request().url())
    requests.push(url)
    const start = Number(url.searchParams.get('start_at'))
    const end = Number(url.searchParams.get('end_at'))
    if (url.pathname.endsWith('/overview')) {
      await route.fulfill({
        json: {
          data: {
            ...emptyStats.overview,
            total_requests: 128,
            terminal_request_count: 128,
            failed_request_count: 2,
            recovered_request_count: 0,
            recovery_known_request_count: 128,
            upstream_request_count: 128,
            upstream_error_count: 2,
            total_input_tokens: 600,
            total_output_tokens: 86,
            total_cache_read_tokens: 320,
            total_cache_write_tokens: 12,
            total_reasoning_tokens: null,
            avg_duration_ms: 120,
            avg_first_token_ms: 40,
            avg_output_tps: 25,
            currency: CURRENCY,
            actual_cost: actualCost ?? { amount: '1.28', known_count: 128, unknown_count: 0 },
          },
        },
      })
    } else if (url.pathname.endsWith('/series')) {
      const bucket = Number(url.searchParams.get('bucket')) * 1000
      const data = []
      // Aggregate durable quarter-hour facts at the requested grain, aligned to request start.
      for (let at = start; at < end; at += bucket) {
        let tokens = 0
        let known = false
        let traffic = false
        for (let quarter = at; quarter < Math.min(at + bucket, end); quarter += QUARTER) {
          if (quarter === MISSING) continue
          traffic = true
          if (quarter === UNKNOWN) continue
          known = true
          tokens += quarter === PEAK ? 1_000_000 : 100
        }
        if (!traffic) continue
        data.push({
          ...emptyStats.series,
          bucket_start: at,
          bucket_ms: bucket,
          request_count: 1,
          terminal_request_count: 1,
          failed_request_count: 0,
          recovered_request_count: 0,
          recovery_known_request_count: 1,
          upstream_request_count: 1,
          upstream_error_count: 0,
          total_input_tokens: known ? tokens : null,
          total_output_tokens: known ? 0 : null,
          total_cache_read_tokens: 80,
          total_cache_write_tokens: 10,
          total_reasoning_tokens: null,
          avg_duration_ms: 120,
          avg_first_token_ms: 40,
          avg_output_tps: 25,
          currency: CURRENCY,
          actual_cost: actualCost ?? {
            amount: known ? '0.01' : '0',
            known_count: known ? 1 : 0,
            unknown_count: known ? 0 : 1,
          },
        })
      }
      await route.fulfill({ json: { data } })
    } else {
      await route.fulfill({ json: { data: [] } })
    }
  })
  return requests
}

for (const scenario of [
  {
    name: 'subscription without attempts',
    cost: { amount: '12.5', known_count: 0, unknown_count: 0 },
    shown: '$12.50',
  },
  {
    name: 'subscription plus unknown usage',
    cost: { amount: '12.5', known_count: 0, unknown_count: 1 },
    shown: '$12.50',
  },
  { name: 'entirely unknown usage', cost: { amount: '0', known_count: 0, unknown_count: 1 }, shown: 'Unknown' },
]) {
  test(`total cost preserves ${scenario.name}`, async ({ page }) => {
    await prepareApp(page)
    await stubStats(page, scenario.cost)
    await page.goto('/stats')
    const metric = page
      .locator('.route-metric-strip__item')
      .filter({ has: page.getByText('Total cost', { exact: true }) })
    await expect(metric.locator('p').nth(1)).toHaveText(scenario.shown)
    await expect(page.getByRole('slider', { name: 'Cost trend chart' })).toHaveCount(0)
  })
}

async function expectCoverage(page: Page, selectedStart: number, end: number, requests: URL[]) {
  const wrapper = page.locator('[data-activity-start]')
  const cells = page.getByRole('group', { name: 'Token activity' }).locator('.token-activity-cell')
  await expect(cells.first()).toBeVisible()
  await expect(async () => {
    const plan = await wrapper.evaluate((el) => ({
      start: Number(el.getAttribute('data-activity-start')),
      end: Number(el.getAttribute('data-activity-end')),
      bucket: Number(el.getAttribute('data-activity-bucket')),
      overflows: el.scrollWidth > el.clientWidth + 1,
    }))
    expect(plan.start).toBe(selectedStart)
    expect(plan.end).toBe(end)
    expect(plan.bucket % QUARTER).toBe(0)
    expect(plan.overflows).toBe(false)
    const starts = await cells.evaluateAll((els) => els.map((el) => Number(el.getAttribute('data-start'))))
    expect(starts.length).toBeLessThanOrEqual(512)
    expect(starts).toEqual(
      Array.from({ length: Math.ceil((end - selectedStart) / plan.bucket) }, (_, i) => selectedStart + i * plan.bucket),
    )
    expect(starts.at(-1)! + plan.bucket).toBeGreaterThanOrEqual(end)
    expect(
      requests.some(
        (url) =>
          url.pathname.endsWith('/series') &&
          Number(url.searchParams.get('start_at')) === selectedStart &&
          Number(url.searchParams.get('end_at')) === end &&
          Number(url.searchParams.get('bucket')) * 1000 === plan.bucket,
      ),
    ).toBe(true)
  }).toPass()
  return { wrapper, cells }
}

test('presets stay strictly inside the selected window, using bars for few buckets and dense grids for longer spans', async ({
  page,
}) => {
  await prepareApp(page)
  const requests = await stubStats(page)
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto('/stats')
  const activityRegion = page.getByRole('region', { name: 'Token activity', exact: true })
  for (const [label, hours, bucket, mode] of [
    ['Last 6h', 6, QUARTER, 'bar'],
    ['Last 24h', 24, QUARTER, 'grid'],
    ['Last 3d', 72, 2 * QUARTER, 'grid'],
    ['Last 7d', 168, HOUR, 'grid'],
    ['Last 90d', 2160, 8 * HOUR, 'grid'],
  ] as const) {
    await page.locator('[data-slot="select-trigger"]').click()
    await page.getByRole('option', { name: label, exact: true }).click()
    const { wrapper } = await expectCoverage(page, END - hours * HOUR, END, requests)
    await expect(wrapper).toHaveAttribute('data-activity-bucket', String(bucket))
    await expect(wrapper).toHaveAttribute('data-activity-mode', mode)
    await expect(activityRegion.locator('.token-activity-ramp')).toHaveCount(mode === 'grid' ? 1 : 0)
    const latency = page.getByLabel('Latency and speed chart', { exact: true })
    await expect(latency).toBeVisible()
    await expect(async () => {
      const activityBox = (await wrapper.boundingBox())!
      const latencyBox = (await latency.boundingBox())!
      expect(Math.abs(activityBox.y - latencyBox.y)).toBeLessThanOrEqual(1)
      expect(Math.abs(activityBox.y + activityBox.height - latencyBox.y - latencyBox.height)).toBeLessThanOrEqual(1)
      expect(await wrapper.evaluate((el) => el.scrollHeight > el.clientHeight)).toBe(false)
    }).toPass()
  }
})

test('grid scopes strictly to the selected window, highlighting in-range peaks while keeping missing zero and null unknown', async ({
  page,
}) => {
  await prepareApp(page)
  const requests = await stubStats(page)
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto('/stats')

  // 默认 24h 窗口包含 PEAK（9h 前）、MISSING 与 UNKNOWN，且不渲染早于 24h 的格子。
  const dayStart = END - 24 * HOUR
  await expectCoverage(page, dayStart, END, requests)
  const peak = page.locator(`.token-activity-cell[data-start="${PEAK}"]`)
  await expect(peak).toHaveAttribute('aria-label', /Token: 1,000,080$/)
  await expect(peak).toHaveAttribute('data-intensity', '1')
  const newest = page.locator(`.token-activity-cell[data-start="${END - QUARTER}"]`)
  await expect(newest).toHaveAttribute('aria-label', /Token: 180$/)
  await expect(newest).toHaveAttribute('data-intensity', '0')
  await expect(page.locator(`.token-activity-cell[data-start="${MISSING}"]`)).toHaveAttribute('aria-label', /Token: 0$/)
  await expect(page.locator(`.token-activity-cell[data-start="${UNKNOWN}"]`)).toHaveAttribute(
    'aria-label',
    /token usage unknown\s+Token: —$/,
  )
  const openTooltip = page.locator('[data-slot="tooltip-content"][data-state$="open"]')
  await newest.hover()
  await expect(openTooltip).toContainText('Token: 180')
  await expect(openTooltip).toContainText('08:00')
  await expect(openTooltip).not.toContainText(/input|output|total tokens/i)
  await peak.click()
  await expect(openTooltip).toContainText('Token: 1,000,080')
  await page.locator(`.token-activity-cell[data-start="${UNKNOWN}"]`).hover()
  await expect(openTooltip).toContainText('token usage unknown')

  // 切到 Last 6h 后，9h 前的 PEAK 不再出现（绝不越界向左补历史）。
  await page.locator('[data-slot="select-trigger"]').click()
  await page.getByRole('option', { name: 'Last 6h', exact: true }).click()
  const selectedStart = END - 6 * HOUR
  await expectCoverage(page, selectedStart, END, requests)
  await expect(peak).toHaveCount(0)
  for (const endpoint of ['overview', 'models', 'providers', 'api-keys']) {
    expect(
      requests.some(
        (url) =>
          url.pathname.endsWith(`/${endpoint}`) &&
          Number(url.searchParams.get('start_at')) === selectedStart &&
          Number(url.searchParams.get('end_at')) === END,
      ),
    ).toBe(true)
  }
  expect(
    requests.some(
      (url) =>
        url.pathname.endsWith('/series') &&
        url.searchParams.get('bucket') === '3600' &&
        Number(url.searchParams.get('start_at')) === selectedStart &&
        Number(url.searchParams.get('end_at')) === END,
    ),
  ).toBe(true)
})

test('project heat and bar heights include cached input once, with full readings at both narrow edges', async ({
  page,
}) => {
  await prepareApp(page)
  await page.addInitScript(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.clock.setFixedTime(END - 8 * 60_000)
  await page.setViewportSize({ width: 320, height: 780 })
  const project = { id: 'team', name: 'Team', is_enabled: true }
  await page.route('**/api/v1/projects', (route) => route.fulfill({ json: { data: { items: [project], total: 1 } } }))
  await page.route('**/api/v1/projects/team', (route) => route.fulfill({ json: { data: project } }))
  await page.route('**/api/v1/stats/**', (route) => {
    const { pathname, searchParams } = new URL(route.request().url())
    if (!/\/(overview|series)$/.test(pathname)) return route.fulfill({ json: { data: [] } })
    if (searchParams.get('project_ids') !== 'team') return route.fulfill({ status: 400 })
    const bucket_ms = Number(searchParams.get('bucket')) * 1000
    const start = Number(searchParams.get('start_at'))
    const end = Number(searchParams.get('end_at'))
    const usage = {
      total_input_tokens: 10,
      total_output_tokens: 8,
      total_cache_read_tokens: 90,
      total_cache_write_tokens: 5,
    }
    const data = pathname.endsWith('/overview')
      ? {
          ...emptyStats.overview,
          ...usage,
          total_requests: 2,
          total_input_tokens: 60,
          total_output_tokens: 10,
          currency: CURRENCY,
          billing: emptyMoney,
        }
      : [
          { ...emptyStats.series, ...usage, request_count: 1, bucket_start: start, bucket_ms },
          {
            ...emptyStats.series,
            ...usage,
            request_count: 1,
            bucket_start: end - bucket_ms,
            bucket_ms,
            total_input_tokens: 50,
            total_output_tokens: 2,
            total_cache_read_tokens: 0,
          },
        ]
    return route.fulfill({ json: { data } })
  })
  const activity = page.getByRole('region', { name: 'Token 活动', exact: true })
  const cells = activity.locator('.token-activity-cell')
  const tooltip = page.locator('[data-slot="tooltip-content"][data-state$="open"]')
  for (const [hours, mode] of [
    [2160, 'grid'],
    [6, 'bar'],
  ] as const) {
    const start = END - hours * HOUR
    await page.goto(`/projects/team/stats?start_at=${start}&end_at=${END}`)
    await expect(activity.locator('[data-activity-mode]')).toHaveAttribute('data-activity-mode', mode)
    await expect(activity.locator('strong')).toHaveText(['160'])
    await expect(cells.first()).toHaveAttribute('data-start', String(start))
    await expect(cells.first()).toHaveAttribute('data-intensity', '1')
    await expect(cells.last()).toHaveAttribute('data-intensity', '0')
    if (mode === 'bar') {
      const height = async (index: number) => (await cells.nth(index).locator('span').boundingBox())!.height
      expect(await height(0)).toBeGreaterThan(2 * (await height(-1)))
    }
    for (const [cell, reading] of [
      [cells.first(), 'Token: 108'],
      [cells.nth(1), 'Token: 0'],
      [cells.last(), 'Token: 52'],
    ] as const) {
      await cell.hover()
      await expect(tooltip).toContainText(reading)
      await expect(tooltip).not.toContainText(/输入|输出|总 Token/)
      await expect(tooltip).toBeInViewport({ ratio: 1 })
    }
  }
})

for (const scenario of [
  {
    name: 'Chinese 5000万/1亿',
    locale: 'zh-CN',
    scale: 'chinese' as const,
    region: 'Token 活动',
    preset: '最近 6 小时',
    peakTokens: 90_000_000,
    expectedTicks: ['0', '5000万', '1亿'],
    firstTokenMs: 12_500,
    outputTps: 12_500,
  },
  {
    name: 'Chinese 2.5万亿/5万亿',
    locale: 'zh-CN',
    scale: 'chinese' as const,
    region: 'Token 活动',
    preset: '最近 6 小时',
    peakTokens: 4_500_000_000_000,
    expectedTicks: ['0', '2.5万亿', '5万亿'],
    firstTokenMs: 40,
    outputTps: 25,
  },
  {
    name: 'Chinese 250万亿/500万亿',
    locale: 'zh-CN',
    scale: 'chinese' as const,
    region: 'Token 活动',
    preset: '最近 6 小时',
    peakTokens: 450_000_000_000_000,
    expectedTicks: ['0', '250万亿', '500万亿'],
    firstTokenMs: 40,
    outputTps: 25,
  },
  {
    name: 'international 25M/50M',
    locale: 'en-US',
    scale: 'international' as const,
    region: 'Token activity',
    preset: 'Last 6h',
    peakTokens: 45_000_000,
    expectedTicks: ['0', '25M', '50M'],
    firstTokenMs: 12_500,
    outputTps: 12_500,
  },
  {
    name: 'international 2.5B/5B',
    locale: 'en-US',
    scale: 'international' as const,
    region: 'Token activity',
    preset: 'Last 6h',
    peakTokens: 4_500_000_000,
    expectedTicks: ['0', '2.5B', '5B'],
    firstTokenMs: 40,
    outputTps: 25,
  },
]) {
  test(`bar and traffic charts adapt Y-axis gutter for ${scenario.name} without left clipping`, async ({ page }) => {
    const preferences = new Map([
      [
        'playwright-admin',
        {
          theme: null,
          palette: null,
          locale: scenario.locale,
          number_scale: scenario.scale,
          experimental: null,
          background: null,
          custom: null,
          image: null,
        },
      ],
    ])
    await prepareApp(page, { preferences })
    await page.addInitScript((locale) => localStorage.setItem('stravia-locale', locale), scenario.locale)
    await page.clock.setFixedTime(END - 8 * 60_000)
    await page.route('**/api/v1/stats/**', async (route) => {
      const url = new URL(route.request().url())
      const start = Number(url.searchParams.get('start_at'))
      const end = Number(url.searchParams.get('end_at'))
      if (url.pathname.endsWith('/overview')) {
        return route.fulfill({
          json: {
            data: {
              ...emptyStats.overview,
              total_requests: 42,
              terminal_request_count: 42,
              failed_request_count: 0,
              recovered_request_count: 0,
              recovery_known_request_count: 42,
              upstream_request_count: 42,
              upstream_error_count: 0,
              total_input_tokens: scenario.peakTokens,
              total_output_tokens: 0,
              avg_duration_ms: 120,
              avg_first_token_ms: scenario.firstTokenMs,
              avg_output_tps: scenario.outputTps,
              currency: CURRENCY,
              actual_cost: { amount: '1.28', known_count: 42, unknown_count: 0 },
            },
          },
        })
      }
      if (url.pathname.endsWith('/series')) {
        const bucketMs = Number(url.searchParams.get('bucket')) * 1000
        return route.fulfill({
          json: {
            data: [
              {
                ...emptyStats.series,
                bucket_start: start,
                bucket_ms: bucketMs,
                request_count: 10,
                terminal_request_count: 10,
                recovery_known_request_count: 10,
                upstream_request_count: 10,
                total_input_tokens: scenario.peakTokens,
                total_output_tokens: 0,
                avg_first_token_ms: scenario.firstTokenMs,
                avg_output_tps: scenario.outputTps,
                currency: CURRENCY,
              },
              {
                ...emptyStats.series,
                bucket_start: Math.max(start, end - bucketMs),
                bucket_ms: bucketMs,
                request_count: 10,
                terminal_request_count: 10,
                recovery_known_request_count: 10,
                upstream_request_count: 10,
                total_input_tokens: Math.round(scenario.peakTokens * 0.4),
                total_output_tokens: 0,
                avg_first_token_ms: Math.round(scenario.firstTokenMs * 0.6),
                avg_output_tps: Math.round(scenario.outputTps * 0.6),
                currency: CURRENCY,
              },
            ],
          },
        })
      }
      return route.fulfill({ json: { data: [] } })
    })

    await page.setViewportSize({ width: 1600, height: 900 })
    const start = END - 6 * HOUR
    await page.goto(`/stats?start_at=${start}&end_at=${END}`)
    await page.locator('[data-slot="select-trigger"]').click()
    await page.getByRole('option', { name: scenario.preset, exact: true }).click()

    const activity = page.getByRole('region', { name: scenario.region, exact: true })
    const wrapper = activity.locator('[data-activity-mode="bar"]')
    const latencyRegion = page.getByRole('region', {
      name: scenario.locale === 'zh-CN' ? '延迟与速度' : 'Latency and speed',
      exact: true,
    })
    const availabilityRegion = page.getByRole('region', {
      name: scenario.locale === 'zh-CN' ? '请求成功率' : 'Request success',
      exact: true,
    })
    for (const width of [1600, 390]) {
      await page.setViewportSize({ width, height: 900 })
      await expect(wrapper).toBeVisible()
      await expect(wrapper.locator('.token-activity-cell').first()).toBeVisible()
      await page.evaluate(() => document.fonts.ready)

      const geometry = await wrapper.evaluate((el) => {
        const containerRect = el.getBoundingClientRect()
        const barsRoot = el.querySelector('.token-activity-bars')!
        const barsRect = barsRoot.getBoundingClientRect()
        const tickNodes = Array.from(
          barsRoot.querySelectorAll<HTMLElement>(':scope > div:first-child > div:first-child > span'),
        )
        const plotGroup = barsRoot.querySelector<HTMLElement>('[role="group"]')!
        const plotRect = plotGroup.getBoundingClientRect()
        return {
          containerLeft: containerRect.left,
          barsLeft: barsRect.left,
          plotLeft: plotRect.left,
          ticks: tickNodes.map((node) => {
            const rect = node.getBoundingClientRect()
            return { text: node.textContent?.trim() ?? '', left: rect.left, right: rect.right }
          }),
        }
      })

      expect(geometry.ticks.map((tick) => tick.text)).toEqual(scenario.expectedTicks)
      for (const tick of geometry.ticks) {
        expect(tick.left).toBeGreaterThanOrEqual(geometry.barsLeft - 0.5)
        expect(tick.left).toBeGreaterThanOrEqual(geometry.containerLeft - 0.5)
        expect(tick.right).toBeLessThanOrEqual(geometry.plotLeft + 0.5)
      }

      // 核查同页延迟与速度（左右双轴）及请求成功率图表的刻度文本均落在各自 SVG 容器内，不发生左右裁切。
      for (const region of [latencyRegion, availabilityRegion]) {
        const svg = region.locator('[role="slider"] svg').first()
        await expect(svg.locator('text').first()).toBeVisible()
        const chartBounds = await svg.evaluate((svgEl) => {
          const rect = svgEl.getBoundingClientRect()
          const texts = Array.from(svgEl.querySelectorAll<SVGTextElement>('text')).map((node) => {
            const box = node.getBoundingClientRect()
            return { text: node.textContent?.trim() ?? '', left: box.left, right: box.right }
          })
          return { left: rect.left, right: rect.right, texts }
        })
        expect(chartBounds.texts.length).toBeGreaterThanOrEqual(2)
        for (const item of chartBounds.texts) {
          expect(item.left, `${item.text}`).toBeGreaterThanOrEqual(chartBounds.left - 1)
          expect(item.right, `${item.text}`).toBeLessThanOrEqual(chartBounds.right + 1)
        }
      }
    }

    // 同步核查同数据量级下全局概览「流量趋势」Token 折线图在桌面与 390px 窄屏下的 Y 轴左侧刻度均不被裁切。
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.goto('/admin')
    const trendSection = page.getByRole('region', {
      name: scenario.locale === 'zh-CN' ? '流量趋势' : 'Traffic trend',
      exact: true,
    })
    await trendSection.getByRole('tab', { name: scenario.locale === 'zh-CN' ? 'Token' : 'Tokens', exact: true }).click()
    const activePanel = trendSection.locator('[role="tabpanel"][data-state="active"]')
    const plot = activePanel.locator('.plot')
    await expect(plot.locator('svg text[text-anchor="end"]').first()).toBeVisible()
    for (const width of [1440, 390]) {
      await page.setViewportSize({ width, height: 900 })
      await expect(plot.locator('svg text[text-anchor="end"]').first()).toBeVisible()
      await page.evaluate(() => document.fonts.ready)
      const overviewGeometry = await activePanel.evaluate((panel) => {
        const sectionRect = panel.getBoundingClientRect()
        const plotEl = panel.querySelector<HTMLElement>('.plot')!
        const plotRect = plotEl.getBoundingClientRect()
        const yTicks = Array.from(plotEl.querySelectorAll<SVGTextElement>('svg text[text-anchor="end"]'))
        return {
          sectionLeft: sectionRect.left,
          plotLeft: plotRect.left,
          ticks: yTicks.map((node) => {
            const rect = node.getBoundingClientRect()
            return { text: node.textContent?.trim() ?? '', left: rect.left, right: rect.right }
          }),
        }
      })
      expect(overviewGeometry.ticks.length).toBeGreaterThanOrEqual(2)
      for (const tick of overviewGeometry.ticks) {
        expect(tick.left).toBeGreaterThanOrEqual(overviewGeometry.sectionLeft - 0.5)
        expect(tick.right).toBeLessThanOrEqual(overviewGeometry.plotLeft + 0.5)
      }
    }
  })
}

test('widening the viewport keeps the exact selected window and refines multi-day grids without adding earlier history', async ({
  page,
}) => {
  await prepareApp(page)
  const requests = await stubStats(page)
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto('/stats')
  // 24h 已达后端最细 15m 粒度：加宽窗口仍严格停在 24h 内（96 格），绝不补更早历史。
  const { wrapper, cells } = await expectCoverage(page, END - 24 * HOUR, END, requests)
  expect(Number(await wrapper.getAttribute('data-activity-start'))).toBe(END - 24 * HOUR)
  expect(await cells.count()).toBe(96)
  await page.setViewportSize({ width: 2560, height: 900 })
  await expectCoverage(page, END - 24 * HOUR, END, requests)
  expect(Number(await wrapper.getAttribute('data-activity-start'))).toBe(END - 24 * HOUR)
  expect(await cells.count()).toBe(96)

  // 切回 1600px 并选择 Last 7d（1h 粒度 168 格），再拉宽到 2560px 时自动细化到 30m（336 格）且仍严守 7d 窗口。
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.locator('[data-slot="select-trigger"]').click()
  await page.getByRole('option', { name: 'Last 7d', exact: true }).click()
  await expectCoverage(page, END - 168 * HOUR, END, requests)
  await expect(wrapper).toHaveAttribute('data-activity-bucket', String(HOUR))
  expect(await cells.count()).toBe(168)

  await page.setViewportSize({ width: 2560, height: 900 })
  await expectCoverage(page, END - 168 * HOUR, END, requests)
  await expect(wrapper).toHaveAttribute('data-activity-bucket', String(2 * QUARTER))
  expect(await cells.count()).toBe(336)
})

test('narrow screens coarsen a long custom range without truncating or horizontal scrolling', async ({ page }) => {
  await prepareApp(page)
  const requests = await stubStats(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/stats')
  await page.getByRole('button', { name: 'Date and time range', exact: true }).click()
  const dialog = page.getByRole('dialog')
  await dialog.getByLabel('Start', { exact: true }).fill('2024-01-01T00:00')
  await dialog.getByLabel('End', { exact: true }).fill('2026-01-01T00:00')
  await dialog.getByRole('button', { name: 'Apply range', exact: true }).click()
  const { wrapper } = await expectCoverage(page, Date.UTC(2024, 0, 1), Date.UTC(2026, 0, 1), requests)
  expect(Number(await wrapper.getAttribute('data-activity-bucket'))).toBeGreaterThan(2 * 24 * HOUR)
  expect(
    await page.evaluate(() => document.documentElement.scrollWidth > document.documentElement.clientWidth + 1),
  ).toBe(false)
})

for (const scenario of [
  {
    name: 'includes net input, output, and both cache categories',
    input: 20,
    output: 20,
    read: 80,
    write: 10,
    total: '120',
    shares: [
      ['Input', '8.33%'],
      ['Output', '16.67%'],
      ['Cache read', '66.67%'],
      ['Cache write', '8.33%'],
    ],
  },
  {
    name: 'renders cache-only usage without inventing unreported input or output',
    input: null,
    output: null,
    read: 80,
    write: 10,
    total: '90',
    shares: [
      ['Cache read', '88.89%'],
      ['Cache write', '11.11%'],
    ],
  },
  {
    name: 'keeps reported zero categories distinct from unreported categories',
    input: 0,
    output: null,
    read: 80,
    write: 0,
    total: '80',
    shares: [
      ['Input', '0%'],
      ['Cache read', '100%'],
      ['Cache write', '0%'],
    ],
  },
] as const) {
  test(`token breakdown ${scenario.name}`, async ({ page }) => {
    await prepareApp(page)
    await stubStats(page)
    await page.route('**/api/v1/stats/overview**', async (route) => {
      await route.fulfill({
        json: {
          data: {
            ...emptyStats.overview,
            total_requests: 1,
            terminal_request_count: 1,
            failed_request_count: 0,
            recovered_request_count: 0,
            recovery_known_request_count: 1,
            upstream_request_count: 1,
            upstream_error_count: 0,
            total_input_tokens: scenario.input,
            total_output_tokens: scenario.output,
            total_cache_read_tokens: scenario.read,
            total_cache_write_tokens: scenario.write,
            total_reasoning_tokens: null,
            avg_duration_ms: 1000,
            avg_first_token_ms: 500,
            avg_output_tps: 20,
            currency: CURRENCY,
            actual_cost: { amount: '0.01', known_count: 1, unknown_count: 0 },
          },
        },
      })
    })
    await page.goto('/stats')
    const breakdown = page.getByRole('region', { name: 'Token breakdown', exact: true })
    await expect(breakdown).toBeVisible()
    await expect(breakdown.getByText(scenario.total, { exact: true })).toBeVisible()
    const legend = breakdown.getByRole('listitem')
    await expect(legend).toHaveCount(scenario.shares.length)
    for (const [label, share] of scenario.shares) {
      const category = legend.filter({ has: page.getByText(label, { exact: true }) })
      await expect(category.getByText(label, { exact: true })).toBeVisible()
      await expect(category.getByText(share, { exact: true })).toBeVisible()
    }
  })
}

const rem = 16

async function populateResources(page: Page, total = 12) {
  await page.route('**/api/v1/stats/providers**', async (route) => {
    await route.fulfill({
      json: {
        data: Array.from({ length: total }, (_, index) => ({
          ...emptyStats.provider,
          provider_id: `provider-${index + 1}`,
          provider: `Service ${String(index + 1).padStart(2, '0')}`,
          deleted: false,
          upstream_request_count: (total - index) * 100,
          upstream_error_count: index === 0 ? 3 : 0,
          avg_duration_ms: 100,
          avg_output_tps: 10 + index,
          currency: CURRENCY,
          cost: { amount: '0.01', known_count: 1, unknown_count: 0 },
          subscription: index === 0 ? { cost: emptyMoney, usage_equivalent_cost: emptyMoney, multiple: null } : null,
        })),
      },
    })
  })
  await page.route('**/api/v1/stats/api-keys**', async (route) => {
    await route.fulfill({
      json: {
        data: Array.from({ length: total }, (_, index) => ({
          ...emptyStats.apiKey,
          api_key_id: `key-${index + 1}`,
          api_key_name: `Client ${String(index + 1).padStart(2, '0')}`,
          deleted: false,
          request_count: (total - index) * 100,
          total_input_tokens: 1_234_567 + index,
          total_output_tokens: 234_567 + index,
          cache_read_tokens: 54_321,
          cache_write_tokens: 4_321,
          reasoning_tokens: null,
          last_used_at: END - index * HOUR,
          currency: CURRENCY,
          cost: { amount: '0.02', known_count: 1, unknown_count: 0 },
          billing: emptyMoney,
        })),
      },
    })
  })
  await page.route('**/api/v1/stats/projects**', async (route) => {
    await route.fulfill({
      json: {
        data: Array.from({ length: total }, (_, index) => ({
          ...emptyStats.project,
          project_id: `project-${index + 1}`,
          project_name: `Project ${String(index + 1).padStart(2, '0')}`,
          deleted: false,
          request_count: (total - index) * 100,
          total_input_tokens: 1_234_567 + index,
          total_output_tokens: 234_567 + index,
          cache_read_tokens: 54_321,
          cache_write_tokens: 4_321,
          reasoning_tokens: null,
          last_used_at: END - index * HOUR,
          currency: CURRENCY,
          cost: { amount: '0.02', known_count: 1, unknown_count: 0 },
          billing: emptyMoney,
        })),
      },
    })
  })
  await page.route('**/api/v1/stats/models**', async (route) => {
    await route.fulfill({
      json: {
        data: ['gpt-5', 'claude-opus', 'gemini-pro', 'deepseek', 'qwen'].map((model, index) => ({
          ...emptyStats.model,
          model_id: `model-${index}`,
          deleted: false,
          model,
          request_count: 50 - index * 7,
          total_input_tokens: 100,
          total_output_tokens: 10,
          total_reasoning_tokens: null,
          avg_duration_ms: 100,
          currency: CURRENCY,
          cost: { amount: '0.01', known_count: 1, unknown_count: 0 },
          billing: emptyMoney,
        })),
      },
    })
  })
}

async function usageBoxes(page: Page) {
  const region = (name: string) => page.getByRole('region', { name, exact: true })
  const box = async (name: string) => (await region(name).boundingBox())!
  return {
    region,
    page: (await page.locator('.route-page').boundingBox())!,
    activity: await box('Token activity'),
    latency: await box('Latency and speed'),
    availability: await box('Request success'),
    breakdown: await box('Token breakdown'),
    models: await box('Models'),
    providers: await box('Providers'),
    keys: await box('API Key usage'),
  }
}

test.describe('usage workspace layout', () => {
  test('2560 spends the added width on history, plots and tables while donuts stay bounded', async ({ page }) => {
    await prepareApp(page)
    await stubStats(page)
    await populateResources(page)
    await page.setViewportSize({ width: 2560, height: 1440 })
    await page.goto('/stats')
    const wrapper = page.locator('[data-activity-start]')
    await expect(wrapper.locator('.token-activity-cell').first()).toBeVisible()
    const latencyChart = page.getByLabel('Latency and speed chart', { exact: true })
    await expect(latencyChart).toBeVisible()
    const keyTable = page.getByRole('region', { name: 'API Key usage', exact: true }).getByRole('table')
    await expect(keyTable).toBeVisible()
    const boxes = await usageBoxes(page)
    expect(Math.round(boxes.page.width)).toBe(120 * rem)

    // Activity and latency split the 12-column band evenly (6:6) with aligned 10rem plots and header legend.
    const activityBox = (await wrapper.boundingBox())!
    const latencyBox = (await latencyChart.boundingBox())!
    expect(activityBox.width).toBeGreaterThan(50 * rem)
    expect(latencyBox.width).toBeGreaterThan(50 * rem)
    expect(Math.abs(activityBox.width - latencyBox.width)).toBeLessThanOrEqual(2)
    expect(Math.abs(activityBox.height - 10 * rem)).toBeLessThanOrEqual(1)
    expect(Math.abs(latencyBox.height - 10 * rem)).toBeLessThanOrEqual(1)
    expect(Math.abs(activityBox.y - latencyBox.y)).toBeLessThanOrEqual(1)
    expect(Math.abs(activityBox.y + activityBox.height - latencyBox.y - latencyBox.height)).toBeLessThanOrEqual(1)
    const activityLegendBox = (await boxes.region('Token activity').locator('.token-activity-ramp').boundingBox())!
    expect(activityLegendBox.y + activityLegendBox.height).toBeLessThanOrEqual(activityBox.y)
    const cellSize = await wrapper
      .locator('.token-activity-cell')
      .first()
      .evaluate((el) => el.getBoundingClientRect().width)
    expect(cellSize).toBeLessThanOrEqual(22)

    // Breakdown donuts stay 10-12rem; the request success trend takes the width instead.
    for (const [name, label] of [
      ['Token breakdown', 'Token breakdown'],
      ['Models', 'Share of all requests.'],
    ] as const) {
      const donut = boxes.region(name).locator(`svg[aria-label="${label}"]`)
      const donutBox = (await donut.boundingBox())!
      expect(donutBox.width).toBeGreaterThanOrEqual(10 * rem - 1)
      expect(donutBox.width).toBeLessThanOrEqual(12 * rem + 1)
      expect(Math.abs(donutBox.width - donutBox.height)).toBeLessThanOrEqual(1)
    }
    const availabilityChart = page.getByLabel('Request success chart', { exact: true })
    await expect(availabilityChart).toBeVisible()
    expect(Math.abs((await availabilityChart.boundingBox())!.height - 10 * rem)).toBeLessThanOrEqual(1)
    expect(boxes.availability.width).toBeGreaterThan(boxes.breakdown.width * 2)
    expect(boxes.breakdown.width).toBeLessThanOrEqual(22 * rem)
    expect(boxes.models.width).toBeLessThanOrEqual(28 * rem)

    await expect(async () => {
      const headers = await keyTable
        .getByRole('columnheader')
        .evaluateAll((els) =>
          els.map((el) => ({ text: el.textContent?.trim(), clipped: el.scrollWidth > el.clientWidth + 1 })),
        )
      expect(headers.filter((header) => header.clipped)).toEqual([])
      const scrolls = await keyTable.evaluate((table) => {
        for (let el = table.parentElement; el; el = el.parentElement) {
          if (el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).overflowX !== 'visible') return true
          if (el.matches('section')) break
        }
        return false
      })
      expect(scrolls).toBe(false)
    }).toPass()
    // The identity column absorbs the remaining width.
    const nameColumn = (await keyTable.getByRole('columnheader').first().boundingBox())!
    const requestColumn = (await keyTable.getByRole('columnheader').nth(1).boundingBox())!
    expect(nameColumn.width).toBeGreaterThan(requestColumn.width * 1.5)
  })

  for (const [locale, providerRegion, keyRegion, projectRegion, projectsTab] of [
    ['en-US', 'Providers', 'API Key usage', 'Project usage', 'Projects'],
    ['zh-CN', '供应商', 'API 密钥使用', '项目使用', '项目'],
  ] as const) {
    test(`${locale} pairs provider and usage tables at 80rem and 2560 without scrolling`, async ({ page }) => {
      await prepareApp(page)
      await stubStats(page)
      await populateResources(page)
      await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
      await page.setViewportSize({ width: 1600, height: 1000 })
      await page.goto('/stats')
      const providers = page.getByRole('region', { name: providerRegion, exact: true })
      const keys = page.getByRole('region', { name: keyRegion, exact: true })
      await expect(providers.getByRole('table')).toBeVisible()
      await expect(keys.getByRole('table')).toBeVisible()

      for (const width of [1600, 2560]) {
        await page.setViewportSize({ width, height: 1000 })
        await expect
          .poll(async () => {
            const [providerBox, keyBox] = [(await providers.boundingBox())!, (await keys.boundingBox())!]
            return Math.abs(providerBox.y - keyBox.y) <= 1 && keyBox.x >= providerBox.x + providerBox.width
          })
          .toBe(true)
        for (const section of [providers, keys]) {
          const scrolls = await section.getByRole('table').evaluate((table) => {
            for (let el = table.parentElement; el; el = el.parentElement) {
              if (el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).overflowX !== 'visible') return true
              if (el.matches('section')) break
            }
            return false
          })
          expect(scrolls).toBe(false)
        }
      }

      // Switch the right-hand usage breakdown to Projects and verify it stays paired without overflow.
      await page.setViewportSize({ width: 1600, height: 1000 })
      await keys.getByRole('radio', { name: projectsTab, exact: true }).click()
      const projects = page.getByRole('region', { name: projectRegion, exact: true })
      await expect(projects.getByRole('table')).toBeVisible()
      const [providerBox, projectBox] = [(await providers.boundingBox())!, (await projects.boundingBox())!]
      expect(Math.abs(providerBox.y - projectBox.y)).toBeLessThanOrEqual(1)
      expect(projectBox.x).toBeGreaterThanOrEqual(providerBox.x + providerBox.width)
      const projectScrolls = await projects.getByRole('table').evaluate((table) => {
        for (let el = table.parentElement; el; el = el.parentElement) {
          if (el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).overflowX !== 'visible') return true
          if (el.matches('section')) break
        }
        return false
      })
      expect(projectScrolls).toBe(false)
    })
  }

  test('1440 keeps resource tables and analyses readable in one column', async ({ page }) => {
    await prepareApp(page)
    await stubStats(page)
    await populateResources(page)
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.goto('/stats')
    const keyTable = page.getByRole('region', { name: 'API Key usage', exact: true }).getByRole('table')
    await expect(keyTable).toBeVisible()
    const boxes = await usageBoxes(page)
    expect(boxes.keys.y).toBeGreaterThanOrEqual(boxes.providers.y + boxes.providers.height - 1)
    expect(boxes.keys.width).toBeCloseTo(boxes.page.width, 0)
    // Analyses stack in reading order below the 80rem workspace.
    expect(boxes.latency.y).toBeGreaterThanOrEqual(boxes.activity.y + boxes.activity.height - 1)
  })

  test('the 12-column composition follows workspace width at 80rem and the sidebar toggle, not the viewport', async ({
    page,
  }) => {
    await prepareApp(page)
    await stubStats(page)
    await populateResources(page)
    await page.setViewportSize({ width: 1600, height: 900 })
    await page.goto('/stats')
    const sideBySide = async () => {
      const boxes = await usageBoxes(page)
      return {
        width: boxes.page.width,
        paired: Math.abs(boxes.activity.y - boxes.latency.y) <= 1 && boxes.latency.x > boxes.activity.x,
        breakdownRow:
          Math.abs(boxes.availability.y - boxes.breakdown.y) <= 1 && Math.abs(boxes.breakdown.y - boxes.models.y) <= 1,
        tablesPaired:
          Math.abs(boxes.providers.y - boxes.keys.y) <= 1 && boxes.keys.x >= boxes.providers.x + boxes.providers.width,
      }
    }
    await expect(page.locator('[data-activity-start]').locator('.token-activity-cell').first()).toBeVisible()
    const reference = (await page.locator('.route-page').boundingBox())!.width
    const chrome = 1600 - reference

    for (const [workspace, wide] of [
      [80 * rem - 1, false],
      [80 * rem, true],
    ] as const) {
      await page.setViewportSize({ width: workspace + chrome, height: 900 })
      await expect.poll(async () => Math.round((await sideBySide()).width)).toBe(workspace)
      await expect.poll(async () => (await sideBySide()).paired).toBe(wide)
      await expect.poll(async () => (await sideBySide()).breakdownRow).toBe(wide)
      await expect.poll(async () => (await sideBySide()).tablesPaired).toBe(wide)
    }

    await page.setViewportSize({ width: 1440, height: 900 })
    await expect.poll(async () => (await sideBySide()).paired).toBe(false)
    await expect.poll(async () => (await sideBySide()).tablesPaired).toBe(false)
    await page.keyboard.press('Control+b')
    await expect.poll(async () => (await sideBySide()).paired).toBe(true)
    await expect.poll(async () => (await sideBySide()).tablesPaired).toBe(true)
    await page.keyboard.press('Control+b')
    await expect.poll(async () => (await sideBySide()).paired).toBe(false)
    await expect.poll(async () => (await sideBySide()).tablesPaired).toBe(false)
  })

  for (const locale of ['en-US', 'zh-CN']) {
    for (const theme of ['light', 'dark'] as const) {
      test(`activity and latency boundaries stay aligned without descriptions in ${locale} ${theme}`, async ({
        page,
      }) => {
        await prepareApp(page)
        await stubStats(page)
        await page.addInitScript(
          ({ locale, theme }) => {
            localStorage.setItem('stravia-locale', locale)
            localStorage.setItem('stravia-theme', theme)
          },
          { locale, theme },
        )
        await page.emulateMedia({ colorScheme: theme })
        await page.setViewportSize({ width: 1600, height: 900 })
        await page.goto('/stats')
        await expect(page.locator('html')).toHaveAttribute('lang', locale)
        const wrapper = page.locator('[data-activity-start]')
        await expect(wrapper.locator('.token-activity-cell').first()).toBeVisible()
        const latency = page
          .getByRole('region', { name: locale === 'zh-CN' ? '延迟与速度' : 'Latency and speed', exact: true })
          .getByRole('slider')
        await expect(latency).toBeVisible()
        await expect(async () => {
          const activityBox = (await wrapper.boundingBox())!
          const latencyBox = (await latency.boundingBox())!
          expect(Math.abs(activityBox.y - latencyBox.y)).toBeLessThanOrEqual(1)
          expect(Math.abs(activityBox.y + activityBox.height - latencyBox.y - latencyBox.height)).toBeLessThanOrEqual(1)
          expect(Math.abs(activityBox.height - 10 * rem)).toBeLessThanOrEqual(1)
        }).toPass()
        // Sections carry their title, not a descriptive paragraph.
        await expect(page.locator('.route-section-description')).toHaveCount(0)
      })
    }
  }

  for (const width of [390, 320]) {
    for (const locale of ['en-US', 'zh-CN']) {
      test(`${width}px keeps range, readings and every resource reachable without page overflow in ${locale}`, async ({
        page,
      }) => {
        await prepareApp(page)
        await stubStats(page)
        await populateResources(page)
        await page.addInitScript((locale) => localStorage.setItem('stravia-locale', locale), locale)
        await page.setViewportSize({ width, height: 844 })
        await page.goto('/stats')
        await expect(page.locator('html')).toHaveAttribute('lang', locale)
        const range = page.locator('.range-picker')
        await expect(range).toBeVisible()
        const rangeBox = (await range.boundingBox())!
        expect(rangeBox.x).toBeGreaterThanOrEqual(0)
        expect(rangeBox.x + rangeBox.width).toBeLessThanOrEqual(width)
        await page.locator('[role="slider"]').first().scrollIntoViewIfNeeded()
        await expect(page.locator('[data-activity-start]').locator('.token-activity-cell').first()).toBeVisible()
        await page.locator('.route-mobile-row').last().scrollIntoViewIfNeeded()
        await expect(page.locator('.route-mobile-row').last()).toBeVisible()
        expect(
          await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth + 1),
        ).toBe(true)
        expect(await page.getByRole('main').evaluate((el) => el.scrollWidth <= el.clientWidth + 1)).toBe(true)
      })
    }
  }
})
