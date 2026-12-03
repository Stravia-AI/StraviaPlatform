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
  const chart = page.getByLabel('Token activity chart', { exact: true })
  const bars = chart.locator('[data-bucket-start]')
  await expect(chart).toBeVisible()
  await expect(bars.first()).toBeVisible()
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
    const starts = await bars.evaluateAll((els) => els.map((el) => Number(el.getAttribute('data-bucket-start'))))
    expect(starts.length).toBeLessThanOrEqual(512)
    const expectedCount = Math.ceil((end - selectedStart) / plan.bucket)
    expect(starts).toEqual(Array.from({ length: expectedCount }, (_, i) => selectedStart + i * plan.bucket))
    expect(starts.at(-1)!).toBeLessThan(end)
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
  return { wrapper, chart, bars }
}

test('presets render readable bar buckets strictly scoped to the selected window', async ({ page }) => {
  await prepareApp(page)
  const requests = await stubStats(page)
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto('/stats')
  for (const [label, hours, bucket] of [
    ['Last 6h', 6, QUARTER],
    ['Last 24h', 24, HOUR],
    ['Last 3d', 72, HOUR],
    ['Last 7d', 168, 3 * HOUR],
    ['Last 15d', 360, 6 * HOUR],
  ] as const) {
    await page.locator('[data-slot="select-trigger"]').click()
    await page.getByRole('option', { name: label, exact: true }).click()
    const { wrapper } = await expectCoverage(page, END - hours * HOUR, END, requests)
    await expect(wrapper).toHaveAttribute('data-activity-bucket', String(bucket))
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

test('stacked bars reflect real token magnitude while distinguishing zero and unknown buckets', async ({ page }) => {
  await prepareApp(page)
  const requests = await stubStats(page)
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto('/stats')
  // Default 24h window includes PEAK (END - 9h) as a prominent bar while Last 6h isolates MISSING/UNKNOWN at 15m grain.
  await expectCoverage(page, END - 24 * HOUR, END, requests)
  const peakHour = PEAK
  const normalHour = END - 2 * HOUR
  const peakInputHeight = await page
    .locator(`[data-bucket-start="${peakHour}"] [data-segment="input"]`)
    .evaluate((el) => Number(el.getAttribute('height')))
  const normalInputHeight = await page
    .locator(`[data-bucket-start="${normalHour}"] [data-segment="input"]`)
    .evaluate((el) => Number(el.getAttribute('height')))
  expect(peakInputHeight).toBeGreaterThan(normalInputHeight * 10)

  await page.locator('[data-slot="select-trigger"]').click()
  await page.getByRole('option', { name: 'Last 6h', exact: true }).click()
  const selectedStart = END - 6 * HOUR
  await expectCoverage(page, selectedStart, END, requests)

  const newest = page.locator(`[data-bucket-start="${END - QUARTER}"]`)
  const missing = page.locator(`[data-bucket-start="${MISSING}"]`)
  const unknown = page.locator(`[data-bucket-start="${UNKNOWN}"]`)
  await expect(missing.locator('[data-segment]')).toHaveCount(0)
  await expect(unknown).toHaveAttribute('data-unknown', 'true')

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

  const tooltip = page.getByRole('tooltip')
  await newest.hover()
  await expect(tooltip).toContainText('100')
  await expect(tooltip).toContainText('08:00')
  await unknown.hover()
  await expect(tooltip).toContainText('Providers did not report token usage.')
})

test('widening the viewport keeps the exact selected window without horizontal overflow', async ({ page }) => {
  await prepareApp(page)
  const requests = await stubStats(page)
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto('/stats')
  const { wrapper, bars } = await expectCoverage(page, END - 24 * HOUR, END, requests)
  const before = Number(await wrapper.getAttribute('data-activity-start'))
  const count = await bars.count()
  await page.setViewportSize({ width: 2560, height: 900 })
  await expectCoverage(page, END - 24 * HOUR, END, requests)
  expect(Number(await wrapper.getAttribute('data-activity-start'))).toBe(before)
  expect(await bars.count()).toBe(count)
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
    total: '130',
    shares: [
      ['Input', '15.38%'],
      ['Output', '15.38%'],
      ['Cache read', '61.54%'],
      ['Cache write', '7.69%'],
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
  await page.route('**/api/v1/stats/models**', async (route) => {
    await route.fulfill({
      json: {
        data: ['gpt-5', 'claude-opus', 'gemini-pro', 'deepseek', 'qwen'].map((model, index) => ({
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
    await expect(wrapper.locator('[data-bucket-start]').first()).toBeVisible()
    const latencyChart = page.getByLabel('Latency and speed chart', { exact: true })
    await expect(latencyChart).toBeVisible()
    const keyTable = page.getByRole('region', { name: 'API Key usage', exact: true }).getByRole('table')
    await expect(keyTable).toBeVisible()
    const boxes = await usageBoxes(page)
    expect(Math.round(boxes.page.width)).toBe(120 * rem)

    // Activity history and the latency plot are the widest analyses, with unchanged 10rem plots.
    const activityBox = (await wrapper.boundingBox())!
    const latencyBox = (await latencyChart.boundingBox())!
    expect(activityBox.width).toBeGreaterThan(60 * rem)
    expect(latencyBox.width).toBeGreaterThan(30 * rem)
    expect(Math.abs(activityBox.height - 10 * rem)).toBeLessThanOrEqual(1)
    expect(Math.abs(latencyBox.height - 10 * rem)).toBeLessThanOrEqual(1)
    expect(Math.abs(activityBox.y - latencyBox.y)).toBeLessThanOrEqual(1)
    expect(Math.abs(activityBox.y + activityBox.height - latencyBox.y - latencyBox.height)).toBeLessThanOrEqual(1)
    const barWidth = await wrapper
      .locator('[data-bucket-start] [data-segment="input"]')
      .first()
      .evaluate((el) => el.getBoundingClientRect().width)
    expect(barWidth).toBeGreaterThan(0)
    expect(barWidth).toBeLessThanOrEqual(28.5)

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

  for (const [locale, providerRegion, keyRegion] of [
    ['en-US', 'Providers', 'API Key usage'],
    ['zh-CN', '供应商', 'API 密钥使用'],
  ] as const) {
    test(`${locale} puts the provider and API key tables on one row at 2560 without scrolling`, async ({ page }) => {
      await prepareApp(page)
      await stubStats(page)
      await populateResources(page)
      await page.addInitScript((value) => localStorage.setItem('stravia-locale', value), locale)
      await page.setViewportSize({ width: 2560, height: 1440 })
      await page.goto('/stats')
      const providers = page.getByRole('region', { name: providerRegion, exact: true })
      const keys = page.getByRole('region', { name: keyRegion, exact: true })
      await expect(providers.getByRole('table')).toBeVisible()
      await expect(keys.getByRole('table')).toBeVisible()
      const [providerBox, keyBox] = [(await providers.boundingBox())!, (await keys.boundingBox())!]
      expect(Math.abs(providerBox.y - keyBox.y)).toBeLessThanOrEqual(1)
      expect(keyBox.x).toBeGreaterThanOrEqual(providerBox.x + providerBox.width)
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
      }
    }
    await expect(page.locator('[data-activity-start]').locator('[data-bucket-start]').first()).toBeVisible()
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
    }

    await page.setViewportSize({ width: 1440, height: 900 })
    await expect.poll(async () => (await sideBySide()).paired).toBe(false)
    await page.keyboard.press('Control+b')
    await expect.poll(async () => (await sideBySide()).paired).toBe(true)
    await page.keyboard.press('Control+b')
    await expect.poll(async () => (await sideBySide()).paired).toBe(false)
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
        await expect(wrapper.locator('[data-bucket-start]').first()).toBeVisible()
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
        await expect(page.locator('[data-activity-start]').locator('[data-bucket-start]').first()).toBeVisible()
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
