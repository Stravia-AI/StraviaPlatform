import { emptyStats } from './stats-fixtures'
import { expect, test, type Locator, type Page } from '@playwright/test'

import { prepareApp } from './prepare-app'

const CURRENCY = { kind: 'usd' as const, symbol: '$' }
const knownMoney = { amount: '0.01', known_count: 1, unknown_count: 0 }

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.route('**/api/v1/projects/default', (route) =>
    route.fulfill({ json: { data: { id: 'default', name: 'Default project', is_default: true, is_enabled: true } } }),
  )
  await page.route('**/api/v1/projects', (route) =>
    route.fulfill({
      json: { data: { items: [{ id: 'default', name: 'Default project', is_default: true }], total: 1 } },
    }),
  )
  await page.setViewportSize({ width: 1280, height: 800 })
})

test('empty Chat offers the project model directory instead of a composer', async ({ page }) => {
  await page.goto('/projects/default/chat')

  const main = page.getByRole('main')
  await expect(main.getByRole('heading', { name: 'New conversation', exact: true })).toBeVisible()
  await expect(main.getByRole('link', { name: 'Available models' })).toBeVisible()
  await expect(main.getByRole('textbox', { name: 'Message' })).toHaveCount(0)
})

test('configured Chat offers a composer before the first request', async ({ page }) => {
  await stubConnectableConfiguration(page)
  await page.goto('/projects/default/chat')

  const main = page.getByRole('main')
  await expect(main.getByRole('textbox', { name: 'Message', exact: true })).toBeEditable()
  await expect(main.getByRole('combobox', { name: 'API key', exact: true })).toContainText('Client key')
})

test('Chat does not treat a failed configuration fetch as an empty instance', async ({ page }) => {
  let modelFetchFails = true
  await page.route('**/api/v1/projects/default/models', async (route) => {
    if (modelFetchFails) {
      await route.fulfill({ status: 500, json: { error: 'Configuration fetch failed' } })
      return
    }
    await route.fulfill({ json: { data: [] } })
  })
  await page.goto('/projects/default/chat')

  const main = page.getByRole('main')
  await expect(main.getByRole('alert')).toContainText('Request failed')
  await expect(main.getByRole('link', { name: 'Available models' })).toHaveCount(0)

  modelFetchFails = false
  await main.getByRole('button', { name: 'Retry' }).click()
  await expect(main.getByRole('link', { name: 'Available models' })).toBeVisible()
})

test('Usage analytics exposes a failed latency series and recovers without fabricating zero speed', async ({
  page,
}) => {
  await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
  let seriesFails = true
  await page.route('**/api/v1/stats/series**', async (route) => {
    if (seriesFails && new URL(route.request().url()).searchParams.get('bucket') === '3600') {
      await route.fulfill({ status: 500, json: { error: 'Time series unavailable' } })
      return
    }
    await route.fallback()
  })
  await page.goto('/stats')
  const latency = page
    .locator('section')
    .filter({ has: page.getByRole('heading', { name: 'Latency and speed', exact: true }) })
  const retry = latency.getByRole('button', { name: 'Retry', exact: true })
  await expect(retry).toBeEnabled()
  await expect(page.getByLabel('Latency and speed chart', { exact: true })).toHaveCount(0)
  await expect(page.getByText('0 tok/s', { exact: true })).toHaveCount(0)
  seriesFails = false
  await retry.click()
  await expect(page.getByLabel('Latency and speed chart', { exact: true })).toBeVisible()
  await expect(retry).toHaveCount(0)
})

test('Usage analytics with traffic shows latency with output speed', async ({ page }) => {
  await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
  await page.goto('/stats')

  const latency = page.locator('section').filter({ has: page.getByLabel('Latency and speed chart', { exact: true }) })
  await expect(latency.getByText('40 ms', { exact: true })).toBeVisible()
  await expect(latency.getByText('25 tok/s', { exact: true })).toBeVisible()
  await expect(latency.getByLabel('Latency and speed chart', { exact: true })).toBeVisible()
  await expect(latency.getByText('Duration', { exact: true })).toHaveCount(0)
  const activity = page.getByRole('region', { name: 'Token activity', exact: true })
  await expect(activity.locator('strong')).toHaveText(['1.006K'])
})

for (const routePath of ['/stats']) {
  test(`${routePath} does not turn unknown latency and speed into a zero-valued chart`, async ({ page }) => {
    await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
    await page.route('**/api/v1/stats/overview**', async (route) => {
      await route.fulfill({ json: { data: latencyOverview(null, null) } })
    })
    await page.route('**/api/v1/stats/series**', async (route) => {
      await route.fulfill({ json: { data: [latencyBucket(Date.UTC(2026, 8, 26), 0, null, null)] } })
    })
    await page.goto(routePath)
    await expect(page.locator('.route-metric-strip__item').filter({ hasText: 'Total requests' })).toContainText('12')
    await expect(page.locator('[data-slot="skeleton"]')).toHaveCount(0)
    await expect(page.getByLabel('Latency and speed chart', { exact: true })).toHaveCount(0)
    await expect(page.getByText('0 tok/s', { exact: true })).toHaveCount(0)
    await expect(page.getByRole('button', { name: /Retry/ })).toHaveCount(0)
  })

  test(`${routePath} binds seconds and TPS to independent adaptive linear axes`, async ({ page }) => {
    await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
    const start = new Date(2026, 8, 26, 12).getTime()
    await page.clock.setFixedTime(start + 4 * 3_600_000 + 5 * 60_000)
    let firstTokenFactor = 1
    let tpsFactor = 1
    await page.route('**/api/v1/stats/series**', async (route) => {
      await route.fulfill({
        json: {
          data: [0, 1, 2, 3, 4].map((hour) =>
            latencyBucket(start, hour, (hour + 1) * 200 * firstTokenFactor, (hour + 1) * 10_000 * tpsFactor),
          ),
        },
      })
    })
    await page.goto(routePath)
    const chart = page.getByLabel('Latency and speed chart', { exact: true })
    await expect(chart).toBeVisible()
    const firstToken = chart.getByLabel('Time to first token', { exact: true })
    const tps = chart.getByLabel('TPS', { exact: true })
    const left = chart.getByLabel('Time to first token axis', { exact: true })
    const right = chart.getByLabel('TPS axis', { exact: true })
    await expect(left).toBeVisible()
    await expect(right).toBeVisible()
    await expect(chart.getByText('s', { exact: true })).toBeVisible()
    await expect(chart.getByText('tok/s', { exact: true })).toBeVisible()
    expect(await firstToken.evaluate((el) => getComputedStyle(el).strokeDasharray)).toBe('none')
    expect(await tps.evaluate((el) => getComputedStyle(el).strokeDasharray)).not.toBe('none')
    await waitForSettledLatencyCurves(chart)
    const baseline = await axisGeometry(chart)
    expect(baseline.leftTicks[0]).toBeLessThanOrEqual(0.2)
    expect(baseline.rightTicks[0]).toBeLessThanOrEqual(10_000)
    expect(baseline.leftTicks.at(-1)!).toBeGreaterThanOrEqual(1)
    expect(baseline.rightTicks.at(-1)!).toBeGreaterThanOrEqual(50_000)
    for (const [axis, value, curveY] of [
      [baseline.leftPositions, 0.2, baseline.firstTokenY],
      [baseline.rightPositions, 10_000, baseline.tpsY],
    ] as const) {
      const lower = axis[0]
      const upper = axis.at(-1)!
      // 真实数值按轴的线性刻度定位；不能仅配上独立标签却绘制归一化伪坐标。
      const expectedY = lower.y + ((upper.y - lower.y) * (value - lower.value)) / (upper.value - lower.value)
      expect(Math.abs(curveY - expectedY)).toBeLessThan(8)
    }
    const firstPoints = await curvePoints(firstToken)
    const tpsPoints = await curvePoints(tps)
    // 相同比例的原始数值应覆盖相同高度，而非让秒值被 TPS 的量级压扁。
    expect(Math.abs(firstPoints[0].y - tpsPoints[0].y)).toBeLessThan(1)
    expect(Math.abs(firstPoints.at(-1)!.y - tpsPoints.at(-1)!.y)).toBeLessThan(1)
    expect(Math.abs(firstPoints[0].y - firstPoints.at(-1)!.y)).toBeGreaterThan(40)
    await chart.focus()
    await chart.press('Home')
    await expect(page.getByRole('tooltip')).toContainText('200 ms')
    await expect(page.getByRole('tooltip')).toContainText('10,000 tok/s')

    tpsFactor = 100
    await page.reload()
    await expect
      .poll(async () => (await axisGeometry(chart)).rightTicks.at(-1))
      .toBeGreaterThan(baseline.rightTicks.at(-1)! * 50)
    await waitForSettledLatencyCurves(chart)
    const tpsScaled = await axisGeometry(chart)
    expect(tpsScaled.leftTicks).toEqual(baseline.leftTicks)
    // 右轴标签变宽时会动态增大右侧留白并等比收窄绘图区 X 宽度；左轴刻度与 TTFT 曲线的 Y 坐标及相对 X 比例须保持不变。
    expectSameNormalizedCurveGeometry(tpsScaled.firstTokenPath, baseline.firstTokenPath)
    expect(tpsScaled.leftPositions.map(({ y }) => y)).toEqual(baseline.leftPositions.map(({ y }) => y))
    expect(tpsScaled.rightTicks).not.toEqual(baseline.rightTicks)

    firstTokenFactor = 1000
    await page.reload()
    await expect
      .poll(async () => (await axisGeometry(chart)).leftTicks.at(-1))
      .toBeGreaterThan(baseline.leftTicks.at(-1)! * 500)
    await waitForSettledLatencyCurves(chart)
    const bothScaled = await axisGeometry(chart)
    expect(bothScaled.rightTicks).toEqual(tpsScaled.rightTicks)
    expectSameNormalizedCurveGeometry(bothScaled.tpsPath, tpsScaled.tpsPath)
    expect(bothScaled.rightPositions.map(({ y }) => y)).toEqual(tpsScaled.rightPositions.map(({ y }) => y))
    expect(bothScaled.leftTicks).not.toEqual(tpsScaled.leftTicks)
  })

  test(`${routePath} retains known metrics, genuine zero speed and smooth continuous curves without forged dots`, async ({
    page,
  }) => {
    await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
    const start = new Date(2026, 8, 26, 12).getTime()
    await page.clock.setFixedTime(start + 9 * 3_600_000 + 5 * 60_000)
    let overviewFirstToken: number | null = null
    let overviewTps: number | null = 0
    await page.route('**/api/v1/stats/overview**', async (route) => {
      await route.fulfill({ json: { data: latencyOverview(overviewFirstToken, overviewTps) } })
    })
    await page.route('**/api/v1/stats/series**', async (route) => {
      await route.fulfill({
        json: {
          data: [
            latencyBucket(start, 0, 200, 10_000),
            latencyBucket(start, 1, null, 20_000),
            latencyBucket(start, 2, null, 30_000),
            latencyBucket(start, 3, 800, 40_000),
            latencyBucket(start, 4, 1000, null),
            latencyBucket(start, 5, 1200, null),
            latencyBucket(start, 6, 1400, 0),
            // 第七小时没有请求：曲线保持平滑连续，但不能在空桶捏造实测圆点或悬浮值。
            latencyBucket(start, 8, 1800, 50_000),
            latencyBucket(start, 9, 2000, 0),
          ],
        },
      })
    })
    await page.goto(routePath)
    const chart = page.getByLabel('Latency and speed chart', { exact: true })
    await expect(chart).toBeVisible()
    const section = page.locator('section').filter({ has: chart })
    await expect(section.getByText('—', { exact: true })).toBeVisible()
    await expect(section.getByText('0 tok/s', { exact: true })).toBeVisible()
    await waitForSettledLatencyCurves(chart)
    for (const metric of ['Time to first token', 'TPS']) {
      const d = (await chart.getByLabel(metric, { exact: true }).getAttribute('d'))!
      expect((d.match(/M/g) ?? []).length).toBe(1)
      expect(d).toContain('C')
    }
    // 静止状态下不画常驻节点圆点噪点；聚焦或悬停时仅对当前桶非 null 指标展示贴线高亮圆点。
    await expect(chart.locator('circle')).toHaveCount(0)
    await chart.focus()
    await chart.press('Home')
    await expect(chart.locator('[data-slot="active-guide"]')).toHaveCount(1)
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveCount(2)

    // 第 1 小时只有 TPS（TTFT 为 null）：只画 1 个高亮圆点且 tooltip 不捏造 TTFT。
    await chart.press('ArrowRight')
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveCount(1)
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveAttribute('fill', 'var(--chart-1)')
    await expect(page.getByRole('tooltip')).toContainText('—')
    await expect(page.getByRole('tooltip')).toContainText('20,000 tok/s')

    // 第 4 小时只有 TTFT（TPS 为 null）：只画 1 个高亮圆点。
    for (let hour = 1; hour < 4; hour++) await chart.press('ArrowRight')
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveCount(1)
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveAttribute('fill', 'var(--chart-2)')
    await expect(page.getByRole('tooltip')).toContainText('1 s')
    await expect(page.getByRole('tooltip')).toContainText('—')

    // 第 6 小时 TTFT 1.4 s、TPS 0 tok/s：两者均有圆点且 0 tok/s 保留真实零值。
    await chart.press('ArrowRight')
    await chart.press('ArrowRight')
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveCount(2)
    await expect(page.getByRole('tooltip')).toContainText('1.4 s')
    await expect(page.getByRole('tooltip')).toContainText('0 tok/s')

    // 第 7 小时缺桶：无任何高亮圆点，但仍有准线与空读数。
    await chart.press('ArrowRight')
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveCount(0)

    // 第 9 小时末端（TPS = 0）：TPS 高亮圆点精确落在 0 基线上。
    await chart.press('End')
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveCount(2)
    const zeroDotY = Number(await chart.locator('[data-slot="active-dot"][fill="var(--chart-1)"]').getAttribute('cy'))
    const tpsCurveYMax = Math.max(...(await curvePoints(chart.getByLabel('TPS', { exact: true }))).map(({ y }) => y))
    expect(Math.abs(tpsCurveYMax - zeroDotY)).toBeLessThan(1)
    overviewFirstToken = 400
    overviewTps = null
    await page.reload()
    await expect(section.getByText('400 ms', { exact: true })).toBeVisible()
    await expect(section.getByText('—', { exact: true })).toBeVisible()
    await expect(section.getByText('0 tok/s', { exact: true })).toHaveCount(0)
  })
  test(`${routePath} latency stays chronological across repeated clock labels`, async ({ page }) => {
    await stubTraffic(page, { requests: 22, failed: 0, upstreamErrors: 0 })
    const start = new Date(2026, 8, 26, 19).getTime()
    await page.clock.setFixedTime(new Date(start + 24 * 3_600_000 + 5 * 60_000))
    await page.route('**/api/v1/stats/series**', async (route) => {
      const data = Array.from({ length: 25 }, (_, hour) => ({
        ...emptyStats.series,
        bucket_ms: 3_600_000,
        bucket_start: start + hour * 3_600_000,
        request_count: 1,
        terminal_request_count: 1,
        failed_request_count: 0,
        recovered_request_count: 0,
        recovery_known_request_count: 1,
        upstream_request_count: 1,
        upstream_error_count: 0,
        total_input_tokens: 10,
        total_output_tokens: 5,
        total_cache_read_tokens: 0,
        total_cache_write_tokens: 0,
        total_reasoning_tokens: 0,
        avg_duration_ms: 5_000 + (hour % 5) * 1_000,
        avg_first_token_ms: 1_000 + (hour % 3) * 500,
        avg_output_tps: 10_000 + (hour % 5) * 2_000,
        currency: CURRENCY,
        actual_cost: knownMoney,
      })).filter((_, hour) => ![7, 13, 14].includes(hour))
      await route.fulfill({ json: { data } })
    })
    await page.goto(routePath)
    await page.locator('[data-time-window-picker] button[aria-expanded]').click()
    await page.locator('[data-date-time-range-picker]').getByRole('button', { name: 'Last 3d', exact: true }).click()

    const chart = page.getByLabel('Latency and speed chart', { exact: true })
    await expect(chart).toBeVisible()
    await expect(chart.locator('circle')).toHaveCount(0)
    for (const metric of ['Time to first token', 'TPS'] as const) {
      const curve = chart.getByLabel(metric, { exact: true })
      await expect
        .poll(async () =>
          curve.evaluate((element) => {
            const path = element as SVGPathElement
            const length = path.getTotalLength()
            if (length === 0) return false
            let previous = path.getPointAtLength(0).x
            for (let sample = 1; sample <= 200; sample++) {
              const x = path.getPointAtLength((length * sample) / 200).x
              if (x < previous - 0.01) return false
              previous = x
            }
            return previous > path.getPointAtLength(0).x
          }),
        )
        .toBe(true)
    }
    // 缺桶小时不捏造高亮圆点。
    await chart.focus()
    await chart.press('Home')
    for (let hour = 0; hour < 7; hour++) await chart.press('ArrowRight')
    await expect(chart.locator('[data-slot="active-dot"]')).toHaveCount(0)
  })
}

test.describe('touch metric explanations', () => {
  test.use({ hasTouch: true })

  test('touch chart readings stay above the contact point and inside the viewport', async ({ page }) => {
    await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
    await page.setViewportSize({ width: 320, height: 800 })
    await page.goto('/stats')
    const chart = page.getByLabel('Latency and speed chart', { exact: true })
    await chart.scrollIntoViewIfNeeded()
    const bounds = (await chart.boundingBox())!
    const contact = { x: bounds.x + bounds.width / 2, y: bounds.y + bounds.height * 0.7 }
    const session = await page.context().newCDPSession(page)
    try {
      await session.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [contact] })
      const tooltip = page.getByRole('tooltip')
      await expect(tooltip).toBeVisible()
      await expect(tooltip).toContainText('tok/s')
      const tooltipBounds = (await tooltip.boundingBox())!
      expect(tooltipBounds.x).toBeGreaterThanOrEqual(0)
      expect(tooltipBounds.x + tooltipBounds.width).toBeLessThanOrEqual(320)
      expect(tooltipBounds.y).toBeGreaterThanOrEqual(0)
      expect(tooltipBounds.y + tooltipBounds.height).toBeLessThanOrEqual(contact.y - 24)
    } finally {
      await session.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] })
      await session.detach()
    }
  })

  for (const routePath of ['/stats']) {
    test(`${routePath} touch opens and dismisses the latency definition`, async ({ page }) => {
      await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
      await page.setViewportSize({ width: 320, height: 800 })
      await page.goto(routePath)
      const latency = page
        .locator('section')
        .filter({ has: page.getByLabel('Latency and speed chart', { exact: true }) })
      await expect(latency).toBeVisible()
      await latency.getByRole('button', { name: 'About latency and speed' }).tap()
      const explanation = page.getByRole('tooltip')
      await expect(explanation).toBeVisible()
      await expect(explanation).toContainText(/thinking/i)
      await expect(explanation).toContainText('TPS')
      await latency.getByRole('heading').tap()
      await expect(explanation).toHaveCount(0)
    })
  }
})

test('Usage analytics preserves range choices and adaptive latency buckets', async ({ page }) => {
  await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
  const queries: URL[] = []
  const expectedBuckets = new Map<number, string>([
    [6, '3600'],
    [24, '3600'],
    [72, '10800'],
    [168, '21600'],
  ])
  await page.route('**/api/v1/stats/series**', async (route) => {
    const query = new URL(route.request().url())
    const hours = (Number(query.searchParams.get('end_at')) - Number(query.searchParams.get('start_at'))) / 3_600_000
    // Token 活动图按容器宽度向左扩展并独立分桶；这里只拦截双轴折线的自适应趋势查询。
    if (query.searchParams.get('bucket') !== expectedBuckets.get(hours)) {
      await route.fallback()
      return
    }
    queries.push(query)
    await route.fulfill({
      json: { data: [latencyBucket(Math.floor(Date.now() / 3_600_000) * 3_600_000, 0, hours * 1000, hours * 10)] },
    })
  })
  await page.goto('/stats')
  const selector = page.locator('[data-time-window-picker] button[aria-expanded]')
  for (const [label, hours, expectedBucket] of [
    ['Last 6h', 6, '3600'],
    ['Last 24h', 24, '3600'],
    ['Last 3d', 72, '10800'],
    ['Last 7d', 168, '21600'],
  ] as const) {
    await selector.click()
    await page.locator('[data-date-time-range-picker]').getByRole('button', { name: label, exact: true }).click()
    await expect(selector).toContainText(label)
    const chart = page.getByLabel('Latency and speed chart', { exact: true })
    await expect(chart).toBeVisible()
    await chart.focus()
    await chart.press('Home')
    await expect(page.getByRole('tooltip')).toContainText(`${hours} s`)
    const speed = page.getByRole('tooltip').locator('dd').nth(1)
    await expect.poll(async () => parseFloat((await speed.innerText()).replaceAll(',', ''))).toBe(hours * 10)
    await expect(speed).toContainText('tok/s')
    expect(
      queries.some((query) => {
        const start = Number(query.searchParams.get('start_at'))
        const end = Number(query.searchParams.get('end_at'))
        return (
          end - start === hours * 3_600_000 &&
          query.searchParams.get('bucket') === expectedBucket &&
          start % 900_000 === 0 &&
          end % 900_000 === 0 &&
          !query.searchParams.has('hours') &&
          !query.searchParams.has('tz_offset')
        )
      }),
    ).toBe(true)
  }
})

for (const routePath of ['/stats']) {
  test(`${routePath} refreshes chart summary and series after thirty seconds`, async ({ page }) => {
    await page.clock.install({ time: new Date(2026, 8, 26, 19, 5) })
    await page.clock.pauseAt(new Date(2026, 8, 26, 19, 5, 1))
    await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
    let overviewReads = 0
    let seriesReads = 0
    await page.route('**/api/v1/stats/overview**', async (route) => {
      const query = new URL(route.request().url()).searchParams
      if (Number(query.get('end_at')) - Number(query.get('start_at')) !== 86_400_000) {
        await route.fallback()
        return
      }
      const refreshed = overviewReads++ > 0
      await route.fulfill({ json: { data: latencyOverview(refreshed ? 2000 : 1000, refreshed ? 50 : 25) } })
    })
    await page.route('**/api/v1/stats/series**', async (route) => {
      if (new URL(route.request().url()).searchParams.get('bucket') !== '3600') {
        await route.fallback()
        return
      }
      const refreshed = seriesReads++ > 0
      await route.fulfill({
        json: {
          data: [latencyBucket(new Date(2026, 8, 26, 19).getTime(), 0, refreshed ? 2000 : 1000, refreshed ? 50 : 25)],
        },
      })
    })
    await page.goto(routePath)
    const latency = page.locator('section').filter({ has: page.getByLabel('Latency and speed chart', { exact: true }) })
    await expect(latency.getByText('1 s', { exact: true })).toBeVisible()
    await expect(latency.getByText('25 tok/s', { exact: true })).toBeVisible()
    await page.clock.fastForward(29_000)
    await expect(latency.getByText('1 s', { exact: true })).toBeVisible()
    await expect(latency.getByText('25 tok/s', { exact: true })).toBeVisible()
    await page.clock.fastForward(1000)
    await expect(latency.getByText('2 s', { exact: true })).toBeVisible()
    await expect(latency.getByText('50 tok/s', { exact: true })).toBeVisible()
    const chart = latency.getByLabel('Latency and speed chart', { exact: true })
    await chart.focus()
    await chart.press('Home')
    await expect(page.getByRole('tooltip')).toContainText('2 s')
    await expect(page.getByRole('tooltip')).toContainText('50 tok/s')
  })
}

for (const locale of ['en-US', 'zh-CN']) {
  for (const theme of ['light', 'dark']) {
    test(`latency axes, summaries, tooltips and explanations remain readable at 320px in ${locale} ${theme}`, async ({
      page,
    }) => {
      await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
      await page.addInitScript(
        ({ locale, theme }) => {
          localStorage.setItem('stravia-locale', locale)
          localStorage.setItem('stravia-theme', theme)
        },
        { locale, theme },
      )
      await page.emulateMedia({ colorScheme: theme as 'light' | 'dark' })
      await page.setViewportSize({ width: 320, height: 800 })
      for (const path of ['/stats']) {
        await page.goto(path)
        await expect(page.locator('html')).toHaveAttribute('lang', locale)
        const chart = page.getByRole('slider').filter({ has: page.locator('path[aria-label="TPS"]') })
        await expect(chart).toBeVisible()
        await expect(chart.getByText('ms', { exact: true })).toBeVisible()
        await expect(chart.getByText('tok/s', { exact: true })).toBeVisible()
        const section = page.locator('section').filter({ has: chart })
        await expect(section.getByText('40 ms', { exact: true })).toBeVisible()
        await expect(section.getByText('25 tok/s', { exact: true })).toBeVisible()
        const axes = chart.locator('[role="group"][aria-label]').filter({ has: page.locator('text') })
        await expect(axes).toHaveCount(2)
        for (const axis of await axes.all()) {
          await expect(axis).toBeVisible()
          const bounds = await axis.boundingBox()
          expect(bounds!.x).toBeGreaterThanOrEqual(0)
          expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(320)
        }
        expect(await page.getByRole('main').evaluate((element) => element.scrollWidth <= element.clientWidth + 1)).toBe(
          true,
        )
        await chart.focus()
        for (const key of ['Home', 'End']) {
          await chart.press(key)
          const tooltip = page.getByRole('tooltip')
          await expect(tooltip).toBeVisible()
          await expect(tooltip).toContainText('tok/s')
          const bounds = await tooltip.boundingBox()
          expect(bounds!.x).toBeGreaterThanOrEqual(0)
          expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(320)
        }
        await chart.hover()
        const dataTooltip = page.getByRole('tooltip')
        await expect(dataTooltip).toBeVisible()
        const dataBounds = await dataTooltip.boundingBox()
        expect(dataBounds!.x).toBeGreaterThanOrEqual(0)
        expect(dataBounds!.x + dataBounds!.width).toBeLessThanOrEqual(320)
        await chart.press('Escape')
        const help = section.getByRole('button')
        for (const trigger of await help.all()) {
          await trigger.focus()
          await expect(page.getByRole('tooltip')).toBeVisible()
          const text = await page.getByRole('tooltip').innerText()
          expect(text).toMatch(/thinking|思考/i)
          expect(text).toContain('TPS')
          expect(text).toMatch(/首字|first.token/i)
          const tooltipBounds = await page.getByRole('tooltip').boundingBox()
          expect(tooltipBounds!.x).toBeGreaterThanOrEqual(0)
          expect(tooltipBounds!.x + tooltipBounds!.width).toBeLessThanOrEqual(320)
          await page.keyboard.press('Escape')
        }
        expect(await help.count()).toBeGreaterThanOrEqual(1)
      }
    })
  }
}

test('Usage analytics includes cache reads once without re-counting writes or reasoning', async ({ page }) => {
  await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
  await page.goto('/stats')

  for (const [label, value] of [
    ['Total tokens', '1.006K'],
    ['Input', '588'],
    ['Output', '86'],
    ['Cache read', '320'],
    ['Cache write', '12'],
  ]) {
    await expect(
      page.locator('.route-metric-strip__item').filter({ has: page.getByText(label, { exact: true }) }),
    ).toContainText(value)
  }
  await expect(page.getByText('Reasoning', { exact: true })).toHaveCount(0)

  const apiKeyUsage = page
    .locator('section')
    .filter({ has: page.getByRole('heading', { name: 'API key usage', exact: true }) })
  const apiKeyTable = apiKeyUsage.getByRole('table', { name: 'API key usage' })
  await expect(apiKeyTable.getByRole('columnheader')).toHaveText([
    'API key',
    'Requests',
    'Token',
    'Billed usage',
    'Last Used',
  ])
  await expect(apiKeyTable.getByRole('button', { name: 'Copy exact value (1,006)' })).toHaveText('1.006K')

  await page.setViewportSize({ width: 390, height: 800 })
  const mobileApiKeyUsage = apiKeyUsage.locator('.route-mobile-list')
  await expect(mobileApiKeyUsage).toContainText('Token 1.006K')
  await expect(mobileApiKeyUsage).not.toContainText(/Input|Output|Cache read|Cache write|RSN/)

  const latency = page.locator('section').filter({ has: page.getByLabel('Latency and speed chart', { exact: true }) })
  await expect(latency.getByText('40 ms', { exact: true })).toBeVisible()
  await expect(latency.getByText('25 tok/s', { exact: true })).toBeVisible()
  await expect(latency.getByText('Duration', { exact: true })).toHaveCount(0)
  await expect(latency.getByLabel('Latency and speed chart', { exact: true })).toBeVisible()
})

test('Usage analytics finishes its first load when breakdowns arrive before the summary', async ({ page }) => {
  await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
  let releaseOverview!: () => void
  const overviewGate = new Promise<void>((resolve) => {
    releaseOverview = resolve
  })
  await page.route('**/api/v1/stats/overview**', async (route) => {
    await overviewGate
    await route.fallback()
  })
  const breakdowns = ['series', 'providers', 'api-keys', 'models'].map((name) =>
    page.waitForResponse((response) => new URL(response.url()).pathname === `/api/v1/stats/${name}`),
  )
  const summary = page.locator('.route-metric-strip')
  const totalRequests = page.locator('.route-metric-strip__item').filter({ hasText: 'Total requests' })
  const latency = page.getByRole('region', { name: 'Latency and speed', exact: true })
  const latencyHeader = latency.locator('.route-section-header')
  const tokenBreakdown = page.getByRole('region', { name: 'Token breakdown', exact: true })
  try {
    await Promise.all([...breakdowns, page.goto('/stats')])
    // 各区段按自身查询渐进加载：已到达的序列先绘图，仍等待汇总的指标条、Token 构成与聚合读数保持占位或中性态。
    await expect(latency.getByLabel('Latency and speed chart', { exact: true })).toBeVisible()
    await expect(latencyHeader.getByText('—', { exact: true })).toHaveCount(2)
    await expect(summary).toHaveAttribute('aria-busy', 'true')
    await expect(summary.locator('[data-slot="skeleton"]').first()).toBeVisible()
    await expect(totalRequests).toHaveCount(0)
    await expect(tokenBreakdown.locator('[data-slot="skeleton"]')).toBeVisible()
    await expect(tokenBreakdown.getByRole('img', { name: 'Token breakdown', exact: true })).toHaveCount(0)
    // 让已返回的分项查询完成订阅通知，再交付汇总，模拟桌面 IPC 的乱序完成。
    await page.evaluate(
      () => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))),
    )
  } finally {
    releaseOverview()
  }
  await expect(summary).toHaveAttribute('aria-busy', 'false')
  await expect(totalRequests).toContainText('12')
  await expect(tokenBreakdown.getByRole('img', { name: 'Token breakdown', exact: true })).toBeVisible()
  await expect(page.getByRole('group', { name: 'Token activity' })).toBeVisible()
  await expect(latency.getByLabel('Latency and speed chart', { exact: true })).toBeVisible()
  await expect(latencyHeader.getByText('40 ms', { exact: true })).toBeVisible()
  await expect(latencyHeader.getByText('25 tok/s', { exact: true })).toBeVisible()
  await expect(page.locator('[data-slot="skeleton"]')).toHaveCount(0)
})

test('Usage analytics exposes an initial query failure and recovers on retry', async ({ page }) => {
  await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
  let seriesFails = true
  await page.route('**/api/v1/stats/series**', async (route) => {
    if (seriesFails) {
      await route.fulfill({ status: 500, json: { error: 'Time series unavailable' } })
      return
    }
    await route.fallback()
  })
  await page.goto('/stats')

  const retryAll = page.getByRole('button', { name: 'Retry all' })
  await expect(retryAll).toBeEnabled()
  await expect(page.locator('.route-metric-strip__item').filter({ hasText: 'Total requests' })).toContainText('12')
  await expect(page.getByRole('group', { name: 'Token activity' })).toHaveCount(0)
  await expect(page.getByLabel('Latency and speed chart', { exact: true })).toHaveCount(0)

  seriesFails = false
  await retryAll.click()
  await expect(page.getByRole('group', { name: 'Token activity' })).toBeVisible()
  await expect(page.getByLabel('Latency and speed chart', { exact: true })).toBeVisible()
  await expect(retryAll).toHaveCount(0)
})

test('API Keys retries a failed key list independently of project options', async ({ page }) => {
  const { promise: gate, resolve: release } = Promise.withResolvers<void>()
  let failing = true
  await page.route('**/api/v1/api-keys', async (route) => {
    if (failing) {
      await route.fulfill({ status: 500, json: { error: 'Unavailable' } })
      return
    }
    await gate
    await route.fallback()
  })
  const projects = page.waitForResponse('**/api/v1/projects')
  await page.goto('/api-keys')
  await (await projects).finished()
  const retry = page.getByRole('button', { name: 'Retry', exact: true })
  const action = page.getByRole('button', { name: 'Create first API key' })
  await expect(retry).toBeEnabled()
  await expect(action).toHaveCount(0)
  failing = false
  const retryRequest = page.waitForRequest('**/api/v1/api-keys')
  await retry.click()
  await retryRequest
  await expect(action).toHaveCount(0)
  release()
  await expect(action).toBeVisible()
  await expect(retry).toHaveCount(0)
  await expect(page.locator('[data-slot="skeleton"]')).toHaveCount(0)
})

for (const scenario of [
  { path: '/api-keys', primary: '/api-keys', dependency: '/projects', action: 'Create first API key' },
  { path: '/models', primary: '/models', dependency: '/providers', action: 'Go to providers' },
]) {
  test(`${scenario.path} finishes its first load when dependencies arrive first`, async ({ page }) => {
    const { promise: primaryGate, resolve: releasePrimary } = Promise.withResolvers<void>()
    await page.route(`**/api/v1${scenario.primary}`, async (route) => {
      await primaryGate
      await route.fallback()
    })
    const dependency = page.waitForResponse(
      (response) => new URL(response.url()).pathname === `/api/v1${scenario.dependency}`,
    )
    await page.goto(scenario.path)
    await (await dependency).finished()
    await expect(page.locator('[data-slot="skeleton"]').first()).toBeVisible()
    // 先交付依赖并完成订阅通知，再让列表请求结束，防止偶然的响应顺序掩盖回归。
    await page.evaluate(
      () => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))),
    )
    const primary = page.waitForResponse(
      (response) => new URL(response.url()).pathname === `/api/v1${scenario.primary}`,
    )
    releasePrimary()
    await (await primary).finished()
    await expect(page.getByText(scenario.action, { exact: true })).toBeVisible()
    await expect(page.locator('[data-slot="skeleton"]')).toHaveCount(0)
  })
}

test('/models recovers from a dependency failure after an ordered retry', async ({ page }) => {
  let failing = true
  const { promise: dependencyGate, resolve: releaseDependency } = Promise.withResolvers<void>()
  await page.route('**/api/v1/providers', async (route) => {
    if (failing) {
      await route.fulfill({ status: 500, json: { error: 'Dependency unavailable' } })
      return
    }
    await dependencyGate
    await route.fallback()
  })
  await page.goto('/models')
  const retry = page.getByRole('button', { name: 'Retry', exact: true })
  await expect(retry).toBeEnabled()
  await expect(page.getByText('Go to providers', { exact: true })).toHaveCount(0)

  failing = false
  const primary = page.waitForResponse((response) => new URL(response.url()).pathname === '/api/v1/models')
  await retry.click()
  await (await primary).finished()
  await expect(page.getByText('Go to providers', { exact: true })).toHaveCount(0)
  releaseDependency()
  await expect(page.getByText('Go to providers', { exact: true })).toBeVisible()
  await expect(retry).toHaveCount(0)
  await expect(page.locator('[data-slot="skeleton"]')).toHaveCount(0)
})

test('empty Model services, Models, API Keys, and logs speak the missing dependency', async ({ page }) => {
  await page.goto('/providers')
  // 空状态只保留一句标题与唯一主操作，不再复述「模型无处可去」。
  await expect(page.locator('[data-slot="empty"]')).toContainText('No providers connected')
  await expect(page.getByText('A model has nowhere to go until you connect a provider.')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Add your first provider' })).toHaveCount(1)
  await expect(page.getByRole('button', { name: 'Add provider' })).toHaveCount(0)

  await page.goto('/models')
  await expect(page.getByText('Connect a provider first')).toBeVisible()
  await expect(page.getByRole('link', { name: 'Go to providers' })).toBeVisible()
  await expect(page.getByRole('link', { name: 'Add model' })).toHaveCount(0)

  await page.goto('/api-keys')
  await expect(page.getByRole('button', { name: 'Create first API key' })).toHaveCount(1)
  await expect(page.getByRole('button', { name: 'Create API key' })).toHaveCount(0)

  await page.goto('/logs')
  await expect(page.getByRole('button', { name: 'More actions' })).toBeEnabled()
  await expect(page.getByRole('tab', { name: 'Interaction Chains' })).toBeVisible()
})

test('Connect keeps client selection available while exposing missing resource recovery', async ({ page }) => {
  await page.goto('/projects/default/connect')

  await expect(page.locator('#cli-tool')).toBeEnabled()
  await expect(page.locator('#cli-key')).toBeDisabled()
  await expect(page.getByRole('button', { name: 'Go to models', exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Create an API key', exact: true }).click()
  await expect(page.getByRole('heading', { name: 'Create API key', exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Cancel', exact: true }).click()
  await expect(page.getByRole('link', { name: 'Continue setup', exact: true })).toBeVisible()
})

test('API Key editor keeps compact controls and help inside the editor', async ({ page }) => {
  await page.goto('/api-keys')
  await page.getByRole('button', { name: 'Create first API key' }).click()

  const overlay = page.locator('[data-slot="sheet-content"]')
  const rpm = page.locator('#api-key-rpm-limit')
  await expect(overlay.getByRole('heading', { name: 'Create API key' })).toBeVisible()
  await expect(rpm).toBeVisible()
  await expect(overlay.getByLabel('Expires at')).toBeVisible()
  // Measure all horizontal coordinates in the same frame while the Sheet can still be sliding.
  const { nameBox, overlayBox, rpmBox, expiresAtBox, rem } = await overlay.evaluate((element) => {
    const measure = (target: Element) => {
      const { x, width } = target.getBoundingClientRect()
      return { x, width }
    }
    return {
      nameBox: measure(element.querySelector('#api-key-name')!),
      overlayBox: measure(element),
      rpmBox: measure(element.querySelector('[data-slot="input-group"]:has(#api-key-rpm-limit)')!),
      expiresAtBox: measure(element.querySelector('[data-slot="input-group"]:has(#api-key-expires)')!),
      rem: parseFloat(getComputedStyle(document.documentElement).fontSize),
    }
  })
  expect(nameBox.width).toBeGreaterThan(8)
  // 名称是自由文本，占满 Sheet 的内容宽度；短控件仍保持各自的语义宽度。
  expect(nameBox.width).toBeGreaterThan(overlayBox.width * 0.8)
  expect(nameBox.width).toBeLessThan(overlayBox.width)

  // RPM 是 7rem 的输入组（含单位后缀），过期时间是 18rem；两者都不随 Sheet 宽度拉伸。
  expect(Math.abs(rpmBox.width - 7 * rem)).toBeLessThanOrEqual(1)
  expect(Math.abs(expiresAtBox.width - 18 * rem)).toBeLessThanOrEqual(1)
  expect(rpmBox.width).toBeLessThan(nameBox.width)
  expect(Math.abs(rpmBox.x - nameBox.x)).toBeLessThan(1)
  expect(Math.abs(expiresAtBox.x - nameBox.x)).toBeLessThan(1)
  const help = page
    .locator('[data-slot="field"]')
    .filter({ has: rpm })
    .getByRole('button', { name: 'More about this field' })
  await help.hover()
  await expect(page.locator('[data-slot="tooltip-content"]')).toBeVisible()

  const save = overlay.getByRole('button', { name: 'Save API key' })
  const cancel = overlay.getByRole('button', { name: 'Cancel' })
  const saveBox = await save.boundingBox()
  const cancelBox = await cancel.boundingBox()
  expect(saveBox?.width ?? 0).toBeLessThan(overlayBox.width * 0.5)
  expect(cancelBox?.width ?? 0).toBeLessThan(overlayBox.width * 0.5)
  expect(Math.abs((saveBox?.y ?? 0) - (cancelBox?.y ?? 0))).toBeLessThan(8)
})

test('deleting an API Key quotes the name on a solid destructive confirm', async ({ page }) => {
  await page.route('**/api/v1/api-keys', async (route) => {
    await route.fulfill({
      json: {
        data: {
          items: [
            {
              id: 'key-gpt',
              key: 'sk-****abcd',
              name: 'GPT key',
              rpm_limit: null,
              is_enabled: true,
              project_id: 'default',
              transparent_injection_enabled: false,
              expires_at: null,
              created_at: '2026-08-17T00:00:00Z',
              updated_at: '2026-08-17T00:00:00Z',
            },
          ],
          total: 1,
        },
      },
    })
  })

  await page.goto('/api-keys')
  await page.getByRole('button', { name: 'More actions for GPT key' }).click()
  await page.getByRole('menuitem', { name: 'Delete API key…' }).click()
  await expect(page.getByRole('heading', { name: 'Delete API key "GPT key"?' })).toBeVisible()
  const confirm = page.getByRole('button', { name: 'Delete API key', exact: true })
  const background = await confirm.evaluate((element) => getComputedStyle(element).backgroundColor)
  expect(background).not.toBe('rgba(0, 0, 0, 0)')
  expect(background).not.toMatch(/rgba\([^)]+,\s*0(\.0+)?\)/)
  expect(background).not.toBe('transparent')
})

function latencyOverview(firstToken: number | null, tps: number | null) {
  return {
    ...emptyStats.overview,
    total_requests: 12,
    terminal_request_count: 12,
    failed_request_count: 0,
    recovered_request_count: 0,
    recovery_known_request_count: 12,
    upstream_request_count: 12,
    upstream_error_count: 0,
    total_input_tokens: 920,
    total_output_tokens: 86,
    total_cache_read_tokens: 320,
    total_cache_write_tokens: 12,
    total_reasoning_tokens: 44,
    avg_duration_ms: 120,
    avg_first_token_ms: firstToken,
    avg_output_tps: tps,
    currency: CURRENCY,
    actual_cost: knownMoney,
  }
}

function latencyBucket(start: number, hour: number, firstToken: number | null, tps: number | null) {
  return {
    ...emptyStats.series,
    bucket_ms: 3_600_000,
    bucket_start: start + hour * 3_600_000,
    request_count: 1,
    terminal_request_count: 1,
    failed_request_count: 0,
    recovered_request_count: 0,
    recovery_known_request_count: 1,
    upstream_request_count: 1,
    upstream_error_count: 0,
    total_input_tokens: 10,
    total_output_tokens: 5,
    total_cache_read_tokens: 0,
    total_cache_write_tokens: 0,
    total_reasoning_tokens: 0,
    avg_duration_ms: 2000,
    avg_first_token_ms: firstToken,
    avg_output_tps: tps,
    currency: CURRENCY,
    actual_cost: knownMoney,
  }
}

async function curvePoints(curve: Locator): Promise<Array<{ x: number; y: number }>> {
  return curve.evaluate((element) => {
    const path = element as SVGPathElement
    const length = path.getTotalLength()
    return Array.from({ length: 2001 }, (_, i) => {
      const point = path.getPointAtLength((length * i) / 2000)
      return { x: point.x, y: point.y }
    })
  })
}

async function waitForSettledLatencyCurves(chart: Locator) {
  // 延迟与速度折线在挂载或重载后会执行 300ms 补间；等两条路径连续数帧不再变化后再采样坐标与 path 字符串。
  await chart.evaluate((element) => {
    const { promise, resolve } = Promise.withResolvers<void>()
    const snapshot = () => {
      const first = element.querySelector('[aria-label="Time to first token"]')?.getAttribute('d') ?? ''
      const tps = element.querySelector('[aria-label="TPS"]')?.getAttribute('d') ?? ''
      return first && tps ? `${first}|${tps}` : ''
    }
    let last = ''
    let steadyFrames = 0
    const sample = () => {
      const current = snapshot()
      steadyFrames = current && current === last ? steadyFrames + 1 : 0
      last = current
      if (steadyFrames >= 3) resolve()
      else requestAnimationFrame(sample)
    }
    requestAnimationFrame(sample)
    return promise
  })
}

function pathCoordinates(path: string | null): Array<{ x: number; y: number }> {
  expect(path).toBeTruthy()
  const coords: Array<{ x: number; y: number }> = []
  for (const match of path!.matchAll(/(-?\d+(?:\.\d+)?),(-?\d+(?:\.\d+)?)/g)) {
    coords.push({ x: Number(match[1]), y: Number(match[2]) })
  }
  expect(coords.length).toBeGreaterThan(1)
  return coords
}

function expectSameNormalizedCurveGeometry(actualPath: string | null, expectedPath: string | null) {
  const actual = pathCoordinates(actualPath)
  const expected = pathCoordinates(expectedPath)
  expect(actual).toHaveLength(expected.length)
  const actualSpan = Math.max(...actual.map(({ x }) => x)) - Math.min(...actual.map(({ x }) => x))
  const expectedSpan = Math.max(...expected.map(({ x }) => x)) - Math.min(...expected.map(({ x }) => x))
  expect(actualSpan).toBeGreaterThan(0)
  expect(expectedSpan).toBeGreaterThan(0)
  const actualMinX = Math.min(...actual.map(({ x }) => x))
  const expectedMinX = Math.min(...expected.map(({ x }) => x))
  for (let i = 0; i < actual.length; i += 1) {
    expect(Math.abs(actual[i].y - expected[i].y)).toBeLessThan(0.05)
    const actualRatio = (actual[i].x - actualMinX) / actualSpan
    const expectedRatio = (expected[i].x - expectedMinX) / expectedSpan
    expect(Math.abs(actualRatio - expectedRatio)).toBeLessThan(0.002)
  }
}

async function axisGeometry(chart: Locator) {
  return chart.evaluate((element) => {
    const ticks = (label: string) => {
      const axis = element.querySelector(`[aria-label="${label}"]`)!
      return Array.from(axis.querySelectorAll('text'))
        .flatMap((text) => {
          const match = text.textContent
            ?.trim()
            .replaceAll(',', '')
            .match(/^(\d+(?:\.\d+)?)\s*([kMG])?(?:\s+(?:s|tok\/s))?$/)
          if (!match) return []
          const multipliers: Record<string, number> = { k: 1000, M: 1_000_000, G: 1_000_000_000 }
          const bounds = text.getBoundingClientRect()
          return [{ value: Number(match[1]) * (multipliers[match[2] ?? ''] ?? 1), y: bounds.y + bounds.height / 2 }]
        })
        .sort((a, b) => a.value - b.value)
    }
    const firstY = (label: string) => {
      const path = element.querySelector<SVGPathElement>(`[aria-label="${label}"]`)!
      const point = path.getPointAtLength(0)
      return new DOMPoint(point.x, point.y).matrixTransform(path.getScreenCTM()!).y
    }
    const leftPositions = ticks('Time to first token axis')
    const rightPositions = ticks('TPS axis')
    return {
      leftTicks: leftPositions.map(({ value }) => value),
      rightTicks: rightPositions.map(({ value }) => value),
      leftPositions,
      rightPositions,
      firstTokenY: firstY('Time to first token'),
      tpsY: firstY('TPS'),
      firstTokenPath: element.querySelector('[aria-label="Time to first token"]')!.getAttribute('d'),
      tpsPath: element.querySelector('[aria-label="TPS"]')!.getAttribute('d'),
    }
  })
}

async function stubConnectableConfiguration(page: Page): Promise<void> {
  await page.route('**/api/v1/projects/default/models', (route) =>
    route.fulfill({
      json: {
        data: [
          { id: 'gpt-5', model_id: 'gpt-5', purpose: 'inference', is_enabled: true, supported_thinking_levels: [] },
        ],
      },
    }),
  )
  await page.route('**/api/v1/api-keys?project_id=default', async (route) => {
    await route.fulfill({
      json: {
        data: {
          items: [
            {
              id: 'key-client',
              key: 'sk-overview-client',
              name: 'Client key',
              rpm_limit: null,
              is_enabled: true,
              project_id: 'default',
              transparent_injection_enabled: false,
              expires_at: null,
              created_at: '2026-01-01T00:00:00Z',
              updated_at: '2026-01-01T00:00:00Z',
            },
          ],
          total: 1,
        },
      },
    })
  })
}

async function stubTraffic(
  page: Page,
  counts: { requests: number; failed: number; upstreamErrors: number },
): Promise<void> {
  await page.route('**/api/v1/stats/overview**', async (route) => {
    await route.fulfill({
      json: {
        data: {
          ...emptyStats.overview,
          total_requests: counts.requests,
          terminal_request_count: counts.requests,
          failed_request_count: counts.failed,
          recovered_request_count: 0,
          recovery_known_request_count: counts.requests,
          upstream_request_count: counts.requests,
          upstream_error_count: counts.upstreamErrors,
          total_input_tokens: 600,
          total_output_tokens: 86,
          total_cache_read_tokens: 320,
          total_cache_write_tokens: 12,
          total_reasoning_tokens: 44,
          avg_duration_ms: 120,
          avg_first_token_ms: 40,
          avg_output_tps: 25,
          currency: CURRENCY,
          actual_cost: knownMoney,
        },
      },
    })
  })
  await page.route('**/api/v1/stats/series**', async (route) => {
    await route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.series,
            bucket_ms: Number(new URL(route.request().url()).searchParams.get('bucket')) * 1000,
            bucket_start:
              Number(new URL(route.request().url()).searchParams.get('end_at')) -
              Number(new URL(route.request().url()).searchParams.get('bucket')) * 1000,
            request_count: counts.requests,
            terminal_request_count: counts.requests,
            failed_request_count: counts.failed,
            recovered_request_count: 0,
            recovery_known_request_count: counts.requests,
            upstream_request_count: counts.requests,
            upstream_error_count: counts.upstreamErrors,
            total_input_tokens: 600,
            total_output_tokens: 86,
            total_cache_read_tokens: 320,
            total_cache_write_tokens: 12,
            total_reasoning_tokens: 44,
            avg_duration_ms: 120,
            avg_first_token_ms: 40,
            avg_output_tps: 25,
            currency: CURRENCY,
            actual_cost: knownMoney,
          },
        ],
      },
    })
  })
  await page.route('**/api/v1/stats/models**', async (route) => {
    await route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.model,
            model_id: 'model-1',
            deleted: false,
            model: 'gpt-5',
            request_count: counts.requests,
            total_input_tokens: 600,
            total_output_tokens: 86,
            total_reasoning_tokens: 44,
            avg_duration_ms: 120,
            currency: CURRENCY,
            cost: knownMoney,
            billing: knownMoney,
          },
        ],
      },
    })
  })
  await page.route('**/api/v1/stats/api-keys**', async (route) => {
    await route.fulfill({
      json: {
        data: [
          {
            ...emptyStats.apiKey,
            api_key_id: 'key-1',
            deleted: false,
            api_key_name: 'Desktop client',
            request_count: counts.requests,
            total_input_tokens: 600,
            total_output_tokens: 86,
            cache_read_tokens: 320,
            cache_write_tokens: 12,
            reasoning_tokens: 44,
            last_used_at: Date.UTC(2026, 7, 26),
            currency: CURRENCY,
            cost: knownMoney,
            billing: knownMoney,
          },
        ],
      },
    })
  })
}

test('Usage analytics keeps optional explanations in help tooltips instead of permanent text', async ({ page }) => {
  await stubTraffic(page, { requests: 12, failed: 0, upstreamErrors: 0 })
  await page.setViewportSize({ width: 1600, height: 900 })
  await page.goto('/stats')
  await expect(page.getByRole('group', { name: 'Token activity' })).toBeVisible()
  await expect(page.getByLabel('Latency and speed chart', { exact: true })).toBeVisible()
  await expect(page.getByRole('region', { name: 'Models', exact: true }).getByRole('listitem')).toHaveCount(1)

  const main = page.getByRole('main')
  for (const removed of [
    'First response and output rate over the same period.',
    'Failed requests by time bucket.',
    'Upstream requests, upstream errors, and output speed for each provider.',
    'Client volume, Token usage, cache reads and writes, and last activity.',
    'Input excludes cache reads and writes. Each reported token counts once.',
    'Share of all requests.',
  ]) {
    await expect(main.getByText(removed, { exact: true })).toHaveCount(0)
  }
  await expect(page.locator('.route-section-description')).toHaveCount(0)

  const tooltip = page.locator('[data-slot="tooltip-content"][data-state$="open"]')
  for (const [region, text] of [
    ['Token activity', 'Each cell'],
    ['Token breakdown', 'Input excludes cache reads and writes. Each reported token counts once.'],
    ['Models', 'Share of all requests.'],
  ] as const) {
    const trigger = page
      .getByRole('region', { name: region, exact: true })
      .getByRole('button', { name: 'More about this field' })
    await trigger.focus()
    await expect(tooltip).toContainText(text)
    const box = (await tooltip.boundingBox())!
    expect(box.x).toBeGreaterThanOrEqual(0)
    expect(box.x + box.width).toBeLessThanOrEqual(1600)
    await page.keyboard.press('Escape')
    await expect(tooltip).toHaveCount(0)
  }
  // Loading mechanics are not product copy.
  await page
    .getByRole('region', { name: 'Token activity', exact: true })
    .getByRole('button', { name: 'More about this field' })
    .focus()
  await expect(tooltip).not.toContainText(/coarser|bucket|loads?/i)
})
