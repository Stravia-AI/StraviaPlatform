import { expect, test, type Page } from '@playwright/test'
import type { WorkerSummaryView } from '../src/lib/types/worker'
import { prepareApp } from './prepare-app'

const local: WorkerSummaryView = {
  id: 'edge-a',
  name: 'Edge A',
  deployment_mode: 'managed_sidecar',
  connection_state: 'online',
  admin_state: 'active',
  notes: '',
  tags: [],
  installed_components: [],
  installed_model_count: 0,
  route_count: 0,
  active_task_count: 0,
  active_download_count: 0,
  created_at: 1700000000000,
  updated_at: 1700000000000,
}
const remote: WorkerSummaryView = {
  ...local,
  id: 'edge',
  name: 'Edge',
  deployment_mode: 'remote',
  connection_state: 'offline',
}

test.use({
  locale: 'zh-CN',
  timezoneId: 'Asia/Shanghai',
  colorScheme: 'dark',
  deviceScaleFactor: 1,
  viewport: { width: 1440, height: 900 },
})

test.beforeEach(async ({ page }) => {
  await prepareApp(page)
  await page.clock.setFixedTime(new Date('2026-12-15T00:03:00+08:00'))
  await page.addInitScript(() => {
    localStorage.setItem('stravia-locale', navigator.language)
    localStorage.setItem('stravia-theme', matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light')
    localStorage.setItem('stravia-experimental-features', 'true')
    localStorage.setItem('stravia-sidebar-state', innerWidth < 768 ? 'collapsed' : 'expanded')
  })
  await page.route('**/api/v1/workers/events**', (route) => route.abort())
})

async function openWorkers(page: Page, rows = [local, remote]) {
  await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: rows } }))
  await page.route(/\/api\/v1\/workers\/(?:edge|edge-a)$/, (route) => {
    const worker = rows.find((row) => route.request().url().endsWith(`/${row.id}`))
    return route.fulfill({
      json: {
        data: {
          ...worker,
          active_task_ids: [],
          active_downloads: [],
          available_capabilities: [],
          capability_slots: [],
          active_component_job_ids: [],
          credentials: [],
        },
      },
    })
  })
  await page.route('**/api/v1/workers/edge-a/models**', (route) => route.fulfill({ json: { data: [] } }))
  await page.route('**/api/v1/workers/edge-a/model-downloads', (route) => route.fulfill({ json: { data: [] } }))
  await page.goto('/admin/workers')
}

async function capture(page: Page, name: string) {
  if (!process.env.RESOURCE_SCREENSHOTS) return
  await page.evaluate(() => document.fonts.ready)
  if (name.endsWith('-workers')) {
    const items = await page.getByRole('article').evaluateAll((nodes) =>
      nodes.map((node) => {
        const { x, y, width, height } = node.getBoundingClientRect()
        return { x, y, width, height }
      }),
    )
    console.log(name, items)
  }
  await page.screenshot({ path: `${process.env.RESOURCE_SCREENSHOTS}/${name}.png`, animations: 'disabled' })
}

test('workers distinguish deployment and connection without inventing load; search and sort survive a detail visit', async ({
  page,
}) => {
  await openWorkers(page)
  const articles = page.getByRole('article')
  const online = page.getByRole('article', { name: 'Edge A' })
  const offline = page.getByRole('article', { name: 'Edge', exact: true })
  await expect(online).toContainText('本地节点')
  await expect(online).toContainText('在线')
  await expect(offline).toContainText('远程节点')
  await expect(offline).toContainText('离线')
  for (const worker of [online, offline]) {
    await expect(worker).not.toContainText(/—|槽位|运行中|下载中|空闲/)
    await expect(worker.getByRole('link', { name: '模型 0' })).toBeVisible()
  }
  expect((await page.getByRole('group', { name: /搜索节点/ }).boundingBox())?.height).toBeCloseTo(32, 0)
  expect((await page.getByRole('button', { name: '在线 1' }).boundingBox())?.height).toBeCloseTo(26, 0)
  await capture(page, 'desktop-workers')
  await page.getByRole('button', { name: '排序', exact: true }).click()
  await page.getByRole('menuitem', { name: /节点/ }).click()
  await expect(articles.first()).toHaveAccessibleName('Edge')
  await page.getByRole('button', { name: '列', exact: true }).click()
  await page.getByRole('menuitemcheckbox', { name: '路由' }).click()
  await page.keyboard.press('Escape')
  await expect(offline.getByRole('link', { name: '路由 0' })).toHaveCount(0)
  await page.getByRole('button', { name: '筛选', exact: true }).click()
  await page.getByRole('dialog').getByRole('button', { name: '远程节点 1' }).click()
  await page.keyboard.press('Escape')
  await expect(page.getByRole('dialog')).toBeHidden()
  await expect(page.getByRole('button', { name: '远程节点 1' })).toHaveAttribute('aria-pressed', 'true')
  const search = page.getByRole('textbox', { name: /搜索节点/ })
  await search.fill('ＥＤＧＥ 在线')
  await page.getByRole('button', { name: '清除搜索和筛选' }).click()
  await search.fill('edge 离线')
  await expect(articles).toHaveCount(1)
  await offline.getByRole('button', { name: /更多操作/ }).click()
  await expect(page.getByRole('menuitem', { name: '停用' })).toBeVisible()
  await expect(page).toHaveURL('/admin/workers')
  await page.keyboard.press('Escape')
  await offline.getByRole('link', { name: 'Edge', exact: true }).click()
  await expect(page).toHaveURL('/admin/workers/edge')
  await page.goBack()
  await expect(search).toHaveValue('edge 离线')
  await search.clear()
  await expect(articles.first()).toHaveAccessibleName('Edge')
  await expect(offline.getByRole('link', { name: '路由 0' })).toHaveCount(0)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.getByRole('button', { name: '筛选', exact: true }).click()
  const panel = page.getByRole('dialog', { name: '筛选' })
  await panel.getByRole('button', { name: '列', exact: true }).click()
  await page.getByRole('menuitemcheckbox', { name: '路由' }).click()
  await panel.getByRole('button', { name: '查看 2 项' }).click()
  await expect(offline.getByRole('link', { name: '路由 0' })).toBeVisible()
})

test('live updates and management actions stay with the right node, not the name or position', async ({ page }) => {
  const { promise, resolve } = Promise.withResolvers<void>()
  await page.route(
    '**/api/v1/workers/events**',
    async (route) => {
      await promise
      const change = { worker_id: local.id, active_task_ids: ['task-1', 'task-2'], timestamp_ms: 1797264200000 }
      const disconnect = {
        worker_id: remote.id,
        connection_state: 'offline',
        admin_state: 'disabled',
        timestamp_ms: 1797264200001,
      }
      await route.fulfill({
        contentType: 'text/event-stream',
        body: `event: worker_tasks_changed\ndata: ${JSON.stringify(change)}\n\nevent: worker_state\ndata: ${JSON.stringify(disconnect)}\n\n`,
      })
    },
    { times: 1 },
  )
  await openWorkers(page, [
    {
      ...remote,
      admin_state: 'disabled',
      connection_state: 'online',
      active_task_count: 4,
      active_download_count: 3,
      tags: ['staging'],
    },
    { ...local, name: remote.name, tags: ['production'] },
  ])
  const production = page.getByRole('article').filter({ hasText: 'production' })
  const staging = page.getByRole('article').filter({ hasText: 'staging' })
  await expect(staging).toContainText('已停用')
  await expect(staging).toContainText('在线')
  await expect(staging).toContainText('4 运行中')
  resolve()
  await expect(staging).toContainText('离线')
  await expect(staging).toContainText('已停用')
  await expect(staging).not.toContainText(/运行中|下载中/)
  await expect(production.getByRole('link', { name: '2 运行中' })).toHaveAttribute(
    'href',
    '/admin/workers/edge-a?view=tasks',
  )
  await page.getByRole('textbox', { name: /搜索节点/ }).fill('STAGING 远程 离线')
  await expect(production).toHaveCount(0)
  await staging.getByRole('button', { name: /更多操作/ }).click()
  await expect(page.getByRole('menuitem', { name: '启用' })).toBeVisible()
  await capture(page, 'state-workers-disabled')
})

test.describe('English light theme', () => {
  test.use({ locale: 'en-US', colorScheme: 'light' })
  test('worker search and menu remain usable as the work area narrows', async ({ page }) => {
    await openWorkers(page)
    const search = page.getByRole('textbox', { name: /Search workers/ })
    await search.fill('edge remote')
    const worker = page.getByRole('article', { name: 'Edge', exact: true })
    await expect(worker).toContainText('Offline')
    for (const width of [1090, 920, 768, 500, 390, 320]) {
      await page.setViewportSize({ width, height: 760 })
      await expect(search).toHaveValue('edge remote')
      await expect(worker.getByRole('button', { name: 'More actions for Edge' })).toBeInViewport()
      expect(await page.getByRole('main').evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
    }
    await worker.getByRole('button', { name: 'More actions for Edge' }).click()
    await expect(page.getByRole('menuitem', { name: 'Disable' })).toBeVisible()
  })
})

test.describe('touch', () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 844 } })
  test('worker menu and detail links are reachable without a mouse', async ({ page }) => {
    await openWorkers(page)
    const worker = page.getByRole('article', { name: 'Edge', exact: true })
    await expect(worker.getByRole('link', { name: '详情' })).toBeInViewport()
    const search = page.getByRole('textbox', { name: /搜索节点/ })
    const quick = page.getByRole('button', { name: '在线 1' })
    const bounds = (await search.boundingBox())!
    expect((await quick.boundingBox())!.y).toBeGreaterThan(bounds.y + bounds.height)
    await capture(page, 'mobile-workers')
    await worker.getByRole('button', { name: /更多操作/ }).tap()
    await expect(page.getByRole('menuitem', { name: '查看详情' })).toBeVisible()
    await expect(page).toHaveURL('/admin/workers')
    await page.keyboard.press('Escape')
    await worker.getByRole('link', { name: '路由 0' }).tap()
    await expect(page).toHaveURL('/admin/workers/edge?view=routes')
    await expect(page.getByText('暂无模型路由引用此节点。')).toBeVisible()
  })
  test('long names and tags wrap without losing workload links, units or actions', async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 780 })
    const busy = {
      ...local,
      name: 'edge-node-'.repeat(5),
      tags: ['east-production-region'.repeat(3)],
      active_task_count: 2,
      active_download_count: 1,
      gpu_summary: {
        primary_name: 'GPU A',
        backend: 'cuda',
        gpu_count: 1,
        total_vram_bytes: 24 * 1024 ** 3,
        used_vram_bytes: 7 * 1024 ** 3,
        free_vram_bytes: 17 * 1024 ** 3,
      },
      telemetry_summary: {
        total_slots: 4,
        used_slots: 2,
        available_slots: 2,
        active_tasks: 2,
        queued_tasks: 0,
        active_downloads: 1,
        available_capabilities: ['chat'],
      },
    }
    await openWorkers(page, [busy, { ...busy, ...remote, active_task_count: 3, active_download_count: 4 }])
    const online = page.getByRole('article', { name: busy.name })
    const offline = page.getByRole('article', { name: remote.name, exact: true })
    await expect(online).toContainText('2/4 槽位')
    await expect(online).toContainText(/7(?:\.0)? GiB/)
    await expect(offline).not.toContainText(/运行中|下载中|槽位|7(?:\.0)? GiB/)
    await expect(online.getByRole('button', { name: /更多操作/ })).toBeInViewport()
    await expect(online.getByRole('link', { name: '2 运行中' })).toHaveAttribute(
      'href',
      '/admin/workers/edge-a?view=tasks',
    )
    expect(await page.getByRole('main').evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
    await capture(page, 'state-workers-narrow')
    await online.getByRole('link', { name: '1 下载中' }).tap()
    await expect(page).toHaveURL('/admin/workers/edge-a?view=models&tab=downloads')
    await expect(page.getByRole('tab', { name: /下载队列/ })).toHaveAttribute('aria-selected', 'true')
    await expect(page.getByText('暂无模型下载任务')).toBeVisible()
  })
})

test('Tab keeps worker notes and policy controls above unsaved actions', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 640 })
  await openWorkers(page)
  await page.goto('/admin/workers/edge-a?view=settings')
  await page.locator('#worker-edit-tags').fill('team')
  const actions = page.locator('[data-editor-actions]')
  await expect(actions.getByRole('button', { name: '取消' })).toBeEnabled()
  for (const id of [
    'worker-edit-notes',
    'worker-policy-max-tasks',
    'worker-policy-max-sessions',
    'worker-policy-max-vram',
    'worker-policy-idle-unload',
    'worker-policy-keep-warm',
  ]) {
    await page.keyboard.press('Tab')
    if (await page.locator('[data-slot="field-hint"]:focus').count()) await page.keyboard.press('Tab')
    const control = page.locator(`#${id}`)
    await expect(control).toBeFocused()
    const field = (await control.boundingBox())!
    expect(field.y + field.height, id).toBeLessThanOrEqual((await actions.boundingBox())!.y)
  }
})

test('empty worker registry offers enrollment, not search recovery', async ({ page }) => {
  await openWorkers(page, [])
  await expect(page.getByText('暂无已注册的执行节点')).toBeVisible()
  await page.getByRole('button', { name: '添加远程节点' }).click()
  await expect(page.getByRole('dialog')).toBeVisible()
})
