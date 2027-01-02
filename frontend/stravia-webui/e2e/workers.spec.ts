import { expect, test, type Page } from '@playwright/test'
import type { WorkerSummaryView } from '../src/lib/types/worker'
import { installDesktop, prepareApp, routePage } from './prepare-app'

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

async function openWorkers(page: Page, rows = [local, remote], textWorker = '') {
  await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: routePage(rows) } }))
  await page.route(/\/api\/v1\/workers\/(?:edge|edge-a|edge-c)$/, (route) => {
    const worker = rows.find((row) => route.request().url().endsWith(`/${row.id}`))
    return route.fulfill({
      json: {
        data: {
          ...worker,
          hardware_snapshot: worker?.arch ? { os: worker.os, arch: worker.arch, gpu_devices: [], storage: {} } : null,
          runtime_snapshot: {
            protocol_version: '1.0',
            supported_features: worker?.id === textWorker ? ['text_retrieval'] : [],
            installed_components: [],
            installed_engines: [],
          },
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
  await page.route('**/api/v1/workers/*/telemetry/history**', (route) =>
    route.fulfill({ json: { data: { points: [], gpu_devices: [], step_ms: 15000, window: '1h' } } }),
  )
  await page.goto('/admin/workers')
}

function installedComponents() {
  return ['audio', 'llama'].map((engine) => ({
    component_id: `engine-${engine}`,
    engine_id: `${engine}.cpp`,
    display_name: `${engine}.cpp`,
    installed: true,
    running: true,
    installed_version: 'v1',
    installed_variant: 'cpu',
    latest_version: 'v2',
    update_available: true,
    available_variants: ['cpu', 'cuda'].map((variant) => ({
      variant,
      label: variant.toUpperCase(),
      supported: true,
      download_available: true,
      size_bytes: 500,
    })),
  }))
}

for (const commit_state of ['committed', 'unknown']) {
  test(`component uninstall ${commit_state} retires confirmation and respects the active job`, async ({ page }) => {
    await openWorkers(page, [local], local.id)
    const forced = commit_state === 'unknown'
    const writes: string[] = []
    let active = false
    await page.route('**/workers/edge-a/components', (route) =>
      route.fulfill({
        json: {
          data: {
            worker_id: local.id,
            components: [{ ...installedComponents()[0], active_job_id: active ? 'queued' : undefined }],
          },
        },
      }),
    )
    await page.route('**/workers/edge-a/components/engine-audio?*', (route) => {
      const mode = new URL(route.request().url()).searchParams.get('drain_mode')
      writes.push(String(mode))
      if (forced && mode === 'graceful')
        return route.fulfill({
          status: 409,
          json: {
            code: 'resource_in_use',
            message: 'In use',
            commit_state: 'none',
            blockers: [{ kind: 'route', id: 'bound', label: 'bound' }],
          },
        })
      active = true
      return route.fulfill({
        status: 500,
        json: { code: 'INTERNAL_ERROR', message: 'Verify', commit_state, retryable: false },
      })
    })
    await page.goto('/admin/workers/edge-a')
    const row = page.locator('[data-component-id="engine-audio"]')
    const remove = row.getByRole('button', { name: '卸载', exact: true })
    await remove.click()
    const dialog = page.getByRole('alertdialog')
    await dialog.getByRole('button', { name: '卸载', exact: true }).click()
    if (forced) await dialog.getByRole('button', { name: '强制停止并卸载' }).click()
    await expect(dialog).toHaveCount(0)
    await expect(remove).toBeDisabled()
    expect(writes).toEqual(forced ? ['graceful', 'force'] : ['graceful'])
  })
}

for (const force of [false, true]) {
  test(`component uninstall terminal event retires ${force ? 'force' : 'regular'} intent until fresh GET`, async ({
    page,
  }) => {
    await openWorkers(page, [local], local.id)
    const sendFrame = Promise.withResolvers<void>()
    const releaseRead = Promise.withResolvers<void>()
    const writes: string[] = []
    let finished = false
    await page.route('**/workers/edge-a/components', async (route) => {
      const installed = !finished || force
      if (finished) await releaseRead.promise
      return route.fulfill({
        json: {
          data: { worker_id: local.id, components: [{ ...installedComponents()[0], installed, running: installed }] },
        },
      })
    })
    await page.route('**/workers/edge-a/components/engine-audio?*', (route) => {
      writes.push(new URL(route.request().url()).searchParams.get('drain_mode') ?? '')
      return route.fulfill({
        status: 409,
        json: {
          code: 'resource_in_use',
          message: 'In use',
          commit_state: 'none',
          blockers: [{ kind: 'route', id: 'bound', label: 'bound' }],
        },
      })
    })
    await page.route(
      '**/workers/events**',
      async (route) => {
        await sendFrame.promise
        finished = true
        const payload = {
          worker_id: local.id,
          component_id: 'engine-audio',
          job_id: 'external',
          timestamp_ms: Date.now(),
          finished: { status: force ? 'installed' : 'uninstalled' },
        }
        await route.fulfill({
          contentType: 'text/event-stream',
          body: `event: component_job\ndata: ${JSON.stringify(payload)}\n\n`,
        })
      },
      { times: 1 },
    )
    await page.goto('/admin/workers/edge-a')
    const row = page.locator('[data-component-id="engine-audio"]')
    const remove = row.getByRole('button', { name: '卸载', exact: true })
    await remove.click()
    const dialog = page.getByRole('alertdialog')
    await expect(dialog).toBeVisible()
    if (force) {
      await dialog.getByRole('button', { name: '卸载', exact: true }).click()
      await expect(dialog.getByRole('button', { name: '强制停止并卸载' })).toBeVisible()
    }
    const read = page.waitForRequest('**/workers/edge-a/components')
    sendFrame.resolve()
    try {
      await read
      await expect(dialog).toHaveCount(0)
      await expect(remove).toBeDisabled()
      await expect(row.getByRole('button', { name: '环境检查' })).toBeDisabled()
    } finally {
      releaseRead.resolve()
    }
    await expect(row.getByRole('button', { name: '环境检查' })).toBeEnabled()
    if (force) await expect(remove).toBeEnabled()
    else await expect(remove).toHaveCount(0)
    await expect(dialog).toHaveCount(0)
    expect(writes).toEqual(force ? ['graceful'] : [])
  })
}
for (const inFlight of [false, true]) {
  test(`component uninstall keeps the next ${inFlight ? 'request' : 'confirmation'} after a previous conflict and terminal event`, async ({
    page,
  }) => {
    await openWorkers(page, [local], local.id)
    const sendFrame = Promise.withResolvers<void>()
    const respond = Promise.withResolvers<void>()
    const writes: string[] = []
    await page.route('**/workers/edge-a/components', (route) =>
      route.fulfill({ json: { data: { worker_id: local.id, components: installedComponents() } } }),
    )
    await page.route('**/workers/edge-a/components/*?*', async (route) => {
      const id = new URL(route.request().url()).pathname.split('/').at(-1)!
      writes.push(id)
      if (id === 'engine-llama') await respond.promise
      await route.fulfill({
        status: 409,
        json: {
          code: 'resource_in_use',
          message: 'In use',
          commit_state: 'none',
          blockers: [{ kind: 'route', id, label: `bound-${id}` }],
        },
      })
    })
    await page.route(
      '**/workers/events**',
      async (route) => {
        await sendFrame.promise
        const payload = {
          worker_id: local.id,
          component_id: 'engine-audio',
          job_id: 'external',
          timestamp_ms: Date.now(),
          finished: { status: 'installed' },
        }
        await route.fulfill({
          contentType: 'text/event-stream',
          body: `event: component_job\ndata: ${JSON.stringify(payload)}\n\n`,
        })
      },
      { times: 1 },
    )
    await page.goto('/admin/workers/edge-a')
    const remove = { name: '卸载', exact: true }
    const dialog = page.getByRole('alertdialog', { name: /确认卸载/ })
    const conflict = page.getByRole('alertdialog', { name: /正在使用中/ })
    const confirm = dialog.getByRole('button', remove)
    await page.locator('[data-component-id="engine-audio"]').getByRole('button', remove).click()
    await confirm.click()
    await expect(conflict).toContainText('bound-engine-audio')
    await conflict.getByRole('button', { name: '关闭', exact: true }).click()
    await expect(conflict).toHaveCount(0)
    await page.locator('[data-component-id="engine-llama"]').getByRole('button', remove).click()
    await expect(dialog).toContainText('本地文本检索引擎')
    if (inFlight) {
      const started = page.waitForRequest('**/workers/edge-a/components/engine-llama?*')
      await confirm.click()
      await started
    }
    const refresh = page.waitForResponse('**/workers/edge-a/components')
    sendFrame.resolve()
    try {
      await refresh
      await expect(dialog).toContainText('本地文本检索引擎')
      if (!inFlight) await confirm.click()
    } finally {
      respond.resolve()
    }
    await expect(conflict).toContainText('bound-engine-llama')
    await expect(conflict).not.toContainText('bound-engine-audio')
    expect(writes).toEqual(['engine-audio', 'engine-llama'])
  })
}

test('component uninstall rechecks jobs that start while confirmation is open', async ({ page }) => {
  await openWorkers(page, [local], local.id)
  const event = Promise.withResolvers<void>()
  let writes = 0
  await page.route('**/workers/edge-a/components', (route) =>
    route.fulfill({ json: { data: { worker_id: local.id, components: installedComponents() } } }),
  )
  await page.route('**/workers/edge-a/components/engine-audio?*', (route) => {
    writes++
    return route.fulfill({ status: 202, json: { data: { job_id: 'duplicate' } } })
  })
  await page.route(
    '**/workers/events**',
    async (route) => {
      await event.promise
      const payload = {
        worker_id: local.id,
        component_id: 'engine-audio',
        job_id: 'new',
        timestamp_ms: Date.now(),
        progress: {
          job_id: 'new',
          component_id: 'engine-audio',
          stage: 'extracting',
          downloaded_bytes: 1,
          total_bytes: 10,
        },
      }
      await route.fulfill({
        contentType: 'text/event-stream',
        body: `event: component_job\ndata: ${JSON.stringify(payload)}\n\n`,
      })
    },
    { times: 1 },
  )
  await page.goto('/admin/workers/edge-a')
  const remove = page
    .locator('[data-component-id="engine-audio"]')
    .getByRole('button', { name: '卸载', exact: true, includeHidden: true })
  await remove.click()
  const dialog = page.getByRole('alertdialog')
  await expect(dialog).toBeVisible()
  event.resolve()
  await expect(remove).toBeDisabled()
  await dialog.getByRole('button', { name: '卸载', exact: true }).click()
  await expect(dialog).toHaveCount(0)
  expect(writes).toBe(0)
})

test('component preflight stays independent when another engine changes variant and checks concurrently', async ({
  page,
}) => {
  await openWorkers(page, [local], local.id)
  const release = Promise.withResolvers<void>()
  await page.route('**/workers/edge-a/components', (route) =>
    route.fulfill({ json: { data: { worker_id: local.id, components: installedComponents() } } }),
  )
  await page.route('**/workers/edge-a/components/*/preflight', async (route) => {
    const component_id = new URL(route.request().url()).pathname.split('/').at(-2)
    if (component_id === 'engine-audio') await release.promise
    await route.fulfill({
      json: {
        data: {
          component_id,
          passed: true,
          os: 'linux',
          arch: 'x86_64',
          available_disk_bytes: 1000,
          detected_backends: ['cpu'],
          checks: [],
        },
      },
    })
  })
  await page.goto('/admin/workers/edge-a')
  const audio = page.locator('[data-component-id="engine-audio"]')
  const llama = page.locator('[data-component-id="engine-llama"]')
  const started = page.waitForRequest('**/engine-audio/preflight')
  await audio.getByRole('button', { name: '环境检查' }).click()
  await started
  await llama.getByRole('radio', { name: 'CUDA' }).click()
  await llama.getByRole('button', { name: '环境检查' }).click()
  await expect(llama.getByRole('button', { name: '重新检查' })).toBeVisible()
  release.resolve()
  await expect(audio.getByRole('button', { name: '重新检查' })).toBeVisible()
})

test('download settings rehydrate after stale readback before another full PUT', async ({ page }) => {
  let fail = false
  let data = {
    mirror_preference: 'auto',
    hf_mirrors: ['https://old.invalid'],
    modelscope_repo_mappings: {},
    shard_concurrency: 4,
  }
  const changes: (typeof data)[] = []
  await page.route('**/workers/hub-credentials', (route) =>
    route.fulfill({ json: { data: { huggingface: { configured: false }, modelscope: { configured: false } } } }),
  )
  await page.route('**/workers/download-settings', (route) => {
    if (route.request().method() === 'PUT') {
      const body = route.request().postDataJSON() as typeof data
      changes.push(body)
      data = { ...body, hf_mirrors: ['https://normalized.invalid'] }
      fail = changes.length === 1
      return route.fulfill({ json: { data: body } })
    }
    if (fail) return route.fulfill({ status: 503, json: { code: 'STORAGE_ERROR', message: 'Offline' } })
    return route.fulfill({ json: { data } })
  })
  await openWorkers(page)
  await page.getByRole('button', { name: '下载设置与仓库凭据' }).click()
  const concurrency = page.locator('#worker-dl-concurrency')
  await concurrency.fill('8')
  const save = page.getByRole('button', { name: '保存下载设置' })
  await save.click()
  const retry = page.locator('#worker-download-policy').getByRole('button', { name: '重试' })
  await expect(retry).toBeVisible()
  await expect(save).toBeDisabled()
  fail = false
  await retry.click()
  await expect(concurrency).toHaveValue('8')
  await expect(page.locator('#worker-dl-hf-mirrors')).toHaveValue('https://normalized.invalid')
  await expect(save).toBeDisabled()
  await concurrency.fill('6')
  await save.click()
  await expect(save).toBeDisabled()
  expect(changes[1]).toMatchObject({ shard_concurrency: 6, hf_mirrors: ['https://normalized.invalid'] })
})

test('hub credential unknown outcome clears the draft and verifies without replay', async ({ page }) => {
  let writes = 0
  let configured = false
  await page.route('**/api/v1/workers/download-settings', (route) =>
    route.fulfill({ json: { data: { mirror_preference: 'auto', hf_mirrors: [], modelscope_repo_mappings: {} } } }),
  )
  await page.route('**/api/v1/workers/hub-credentials', (route) => {
    if (route.request().method() === 'PUT') {
      writes++
      configured = true
      return route.fulfill({
        status: 500,
        json: { code: 'INTERNAL_ERROR', message: 'Verify', commit_state: 'unknown', retryable: false },
      })
    }
    return route.fulfill({ json: { data: { huggingface: { configured }, modelscope: { configured: false } } } })
  })
  await openWorkers(page)
  await page.getByRole('button', { name: /下载设置与仓库凭据|Download settings & credentials/ }).click()
  const input = page.locator('#worker-hub-hf-token')
  await input.fill('fixture-value')
  await page
    .getByRole('button', { name: /^保存$|^Save$/ })
    .first()
    .click()
  await expect(input).toHaveValue('')
  await expect(page.getByRole('button', { name: /^移除$|^Remove$/ })).toBeVisible()
  expect(writes).toBe(1)
})

test('remote quota switch submits one intent and keeps the source online on rejection', async ({ page }) => {
  const source: WorkerSummaryView = { ...local, deployment_mode: 'remote' }
  const target: WorkerSummaryView = { ...remote, admin_state: 'disabled' }
  const writes: string[] = []
  await page.route('**/api/v1/workers/*/activate', (route) => {
    writes.push('activate')
    return route.fulfill({
      status: 409,
      json: {
        code: 'worker_quota_exceeded',
        error: 'Quota exceeded',
        params: { current_online_worker: source, max_online_workers: 1 },
      },
    })
  })
  await page.route('**/api/v1/workers/*/disable', (route) => {
    writes.push('disable')
    return route.abort()
  })
  await page.route('**/api/v1/workers/actions/switch-remote', (route) => {
    writes.push('switch')
    expect(route.request().postDataJSON()).toEqual({ current_worker_id: source.id, target_worker_id: target.id })
    if (writes.length === 2)
      return route.fulfill({
        status: 409,
        json: { code: 'worker_switch_not_ready', message: 'Not ready', commit_state: 'none', retryable: false },
      })
    source.admin_state = 'disabled'
    source.connection_state = 'offline'
    target.admin_state = 'active'
    return route.fulfill({ status: 204 })
  })
  await openWorkers(page, [source, target])
  await page.getByRole('button', { name: '“Edge”的更多操作' }).click()
  await page.getByRole('menuitem', { name: '启用', exact: true }).click()
  const dialog = page.locator('[data-slot="worker-quota-switch-dialog"]')
  await expect(dialog).toContainText('不会探测实时连通性')
  const confirm = dialog.getByRole('button', { name: '停用当前节点并启用' })
  await confirm.click()
  await expect(dialog.getByRole('alert')).toContainText('目标节点必须已绑定')
  expect(writes).toEqual(['activate', 'switch'])
  await confirm.click()
  await expect(dialog).toBeHidden()
  await expect(page.getByRole('article', { name: source.name })).toContainText('离线')
  expect(writes).toEqual(['activate', 'switch', 'switch'])
})

test('remote quota switch keeps read-only verification available after failed refresh and SSE', async ({ page }) => {
  const source: WorkerSummaryView = { ...local, deployment_mode: 'remote' }
  const target: WorkerSummaryView = { ...remote, admin_state: 'disabled' }
  const sse = Promise.withResolvers<void>()
  await page.route(
    '**/api/v1/workers/events**',
    async (route) => {
      await sse.promise
      const change = { worker_id: source.id, active_task_ids: ['task-1'], timestamp_ms: 1797264200000 }
      return route.fulfill({
        contentType: 'text/event-stream',
        body: `event: worker_tasks_changed\ndata: ${JSON.stringify(change)}\n\n`,
      })
    },
    { times: 1 },
  )
  const writes: string[] = []
  await page.route('**/api/v1/workers/*/activate', (route) => {
    writes.push('activate')
    return route.fulfill({
      status: 409,
      json: {
        code: 'worker_quota_exceeded',
        error: 'Quota exceeded',
        params: { current_online_worker: source, max_online_workers: 1 },
      },
    })
  })
  await page.route('**/api/v1/workers/actions/switch-remote', (route) => {
    writes.push('switch')
    return route.fulfill({
      status: 500,
      json: { code: 'OPERATION_COMMITTED', message: 'Verify', commit_state: 'committed', retryable: false },
    })
  })
  await openWorkers(page, [source, target])
  const menu = page.getByRole('button', { name: '“Edge”的更多操作' })
  await menu.click()
  await page.getByRole('menuitem', { name: '启用', exact: true }).click()
  let recovered = false
  await page.route('**/api/v1/workers', (route) =>
    recovered
      ? route.fulfill({
          json: {
            data: routePage([
              { ...source, admin_state: 'disabled', connection_state: 'offline' },
              { ...target, admin_state: 'active' },
            ]),
          },
        })
      : route.fulfill({ status: 503, json: { message: 'Offline' } }),
  )
  await page.getByRole('button', { name: '停用当前节点并启用' }).click()
  await expect(page.getByText('无法加载执行节点列表。', { exact: true })).toBeVisible()
  sse.resolve()
  await expect(page.getByRole('article', { name: source.name })).toContainText('1 运行中')
  await menu.click()
  await expect(page.getByRole('menuitem', { name: '启用', exact: true })).toBeDisabled()
  await page.keyboard.press('Escape')
  const verify = page.getByRole('button', { name: '核实并刷新' })
  await expect(verify).toBeVisible()
  recovered = true
  await verify.click()
  await expect(verify).toBeHidden()
  await expect(page.getByRole('article', { name: source.name })).toContainText('离线')
  await menu.click()
  await expect(page.getByRole('menuitem', { name: '停用', exact: true })).toBeEnabled()
  expect(writes).toEqual(['activate', 'switch'])
})

for (const destination of ['local', 'remote'] as const) {
  test(`failed slot readback stays locked on ${destination} detail after disabled SSE`, async ({ page }) => {
    const host: WorkerSummaryView = { ...local, connection_state: 'offline' }
    const source: WorkerSummaryView = { ...remote, connection_state: 'online' }
    await page.exposeFunction('__desktopWorker', () => ({
      enabled: false,
      process_state: 'stopped',
      worker_id: host.id,
      runtime_root: '/runtime',
      installed_core_version: 'v1',
      log_path: '/logs',
      consecutive_crash_count: 0,
    }))
    await page.route('**/api/v1/auth/state', (route) =>
      route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
    )
    await installDesktop(page, { locale: 'zh-CN', state: { status: 'ready', stage: 'desktop', warnings: [] } })
    const sse = Promise.withResolvers<void>()
    const disabled: WorkerSummaryView = { ...source, admin_state: 'disabled', connection_state: 'offline' }
    await page.route(
      '**/api/v1/workers/events**',
      async (route) => {
        await sse.promise
        const event = {
          worker_id: source.id,
          admin_state: 'disabled',
          connection_state: 'offline',
          timestamp_ms: 1797264200001,
        }
        return route.fulfill({
          contentType: 'text/event-stream',
          body: `event: worker_state\ndata: ${JSON.stringify(event)}\n\n`,
        })
      },
      { times: 1 },
    )
    let disables = 0
    await page.route('**/api/v1/workers/edge/disable', (route) => {
      disables++
      return route.fulfill({
        status: 500,
        json: { code: 'OPERATION_COMMITTED', message: 'Verify', commit_state: 'committed', retryable: false },
      })
    })
    // 详情仍可能返回旧 active 快照；SSE 只能修正列表展示，不能代替权威回读。
    await openWorkers(page, [host, source])
    const enable = page.getByRole('button', { name: '启用本地节点', exact: true })
    await enable.click()
    let recovered = false
    await page.route('**/api/v1/workers', (route) =>
      recovered
        ? route.fulfill({ json: { data: routePage([host, disabled]) } })
        : route.fulfill({ status: 503, json: { message: 'Offline' } }),
    )
    await page.getByRole('button', { name: '停用当前远程节点并启用本地节点' }).click()
    await expect(page.getByText('无法加载执行节点列表。', { exact: true })).toBeVisible()
    sse.resolve()
    const row = page.getByRole('article', { name: source.name, exact: true })
    await expect(row).toContainText('已停用')
    await expect(row).toContainText('离线')
    const detail = destination === 'local' ? host : source
    await page.getByRole('link', { name: detail.name, exact: true }).click()
    await expect(page).toHaveURL(`/admin/workers/${detail.id}`)
    const verify = page.getByRole('button', { name: '核实并刷新' })
    await expect(verify).toBeVisible()
    if (destination === 'local') {
      await expect(enable).toBeDisabled()
    } else {
      await page.getByRole('button', { name: '“Edge”的更多操作' }).click()
      await expect(page.getByRole('menuitem', { name: '停用', exact: true })).toBeDisabled()
      await page.keyboard.press('Escape')
    }
    recovered = true
    await verify.click()
    await expect(verify).toBeHidden()
    if (destination === 'local') await expect(enable).toBeEnabled()
    expect(disables).toBe(1)
    expect(await page.evaluate(() => Reflect.get(window, '__desktopCalls') as string[])).not.toContain(
      'enable_desktop_worker',
    )
  })
}

test('registration slot release verifies committed disable without replaying it', async ({ page }) => {
  const source: WorkerSummaryView = { ...local, deployment_mode: 'remote' }
  const target: WorkerSummaryView = { ...remote, admin_state: 'pending' }
  await openWorkers(page, [source])
  await page.getByRole('button', { name: '添加远程节点' }).click()
  let disables = 0
  let recovered = false
  await page.route('**/api/v1/workers', (route) => {
    if (route.request().method() === 'POST')
      return route.fulfill({
        status: 201,
        json: {
          data: {
            worker: target,
            enrollment_token: { expires_at: 1797265100000, token: 'fixture' },
            quota_warning: { active_online_worker: source, max_online_workers: 1 },
          },
        },
      })
    if (disables && !recovered) return route.fulfill({ status: 503, json: { message: 'Offline' } })
    return route.fulfill({ json: { data: routePage([source, target]) } })
  })
  await page.route('**/api/v1/workers/edge-a/disable', (route) => {
    disables++
    source.connection_state = 'offline'
    source.admin_state = 'disabled'
    return route.fulfill({
      status: 500,
      json: { code: 'OPERATION_COMMITTED', message: 'Verify', commit_state: 'committed', retryable: false },
    })
  })
  await page.locator('#worker-create-name').fill(target.name)
  await page.getByRole('button', { name: '创建并生成令牌' }).click()
  const dialog = page.getByRole('dialog', { name: '接入节点“Edge”' })
  const release = dialog.getByRole('button', { name: '切换在线节点…' })
  await release.click()
  await page.getByRole('button', { name: '停用当前节点', exact: true }).click()
  await expect(page.locator('[data-slot="worker-quota-switch-dialog"]')).toBeHidden()
  const verify = dialog.getByRole('button', { name: '核实并刷新' })
  await expect(verify).toBeVisible()
  await expect(release).toBeHidden()
  recovered = true
  await verify.click()
  await expect(verify).toBeHidden()
  await expect(release).toBeHidden()
  expect(disables).toBe(1)
})

test('worker model tabs scroll in one row and reveal the active download tab on a phone', async ({ page }) => {
  await openWorkers(page)
  await page.setViewportSize({ width: 320, height: 800 })
  await page.goto('/admin/workers/edge-a?view=models&tab=downloads')
  const list = page.getByRole('tablist')
  const tabs = list.getByRole('tab')
  await expect(tabs.last()).toHaveAttribute('aria-selected', 'true')
  expect(await tabs.evaluateAll((items) => new Set(items.map((tab) => tab.getBoundingClientRect().top)).size)).toBe(1)
  expect(await list.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeGreaterThan(0)
  await expect(tabs.last()).toBeInViewport({ ratio: 1 })
  await tabs.first().focus()
  await expect(tabs.first()).toBeInViewport({ ratio: 1 })
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320)
})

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
    await expect(worker).not.toContainText(/—|并发|运行中|下载中|空闲/)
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
    await expect(worker.getByRole('link', { name: 'Edge', exact: true })).toBeInViewport()
    const search = page.getByRole('textbox', { name: /搜索节点/ })
    const quick = page.getByRole('button', { name: '在线 1' })
    const bounds = (await search.boundingBox())!
    expect((await quick.boundingBox())!.y).toBeGreaterThan(bounds.y + bounds.height)
    await capture(page, 'mobile-workers')
    await worker.getByRole('button', { name: /更多操作/ }).tap()
    await expect(page.getByRole('menuitem', { name: '停用' })).toBeVisible()
    await expect(page.getByRole('menuitem', { name: '查看详情' })).toHaveCount(0)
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
    await expect(online).toContainText('并发 2/4')
    await expect(online).toContainText(/7(?:\.0)? GiB/)
    await expect(offline).not.toContainText(/运行中|下载中|并发|7(?:\.0)? GiB/)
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
  const tasks = page.locator('#worker-policy-max-tasks')
  await tasks.fill('0')
  await expect(tasks).toHaveAttribute('aria-invalid', 'true')
  await expect(tasks).toHaveAccessibleDescription(/.+/)
  await tasks.fill('2')
  await expect(tasks).toHaveAttribute('aria-invalid', 'false')
})

test('changing hub while resolving invalidates late results even after returning to the same source', async ({
  page,
}) => {
  await openWorkers(page)
  const gate = Promise.withResolvers<void>()
  const sources: string[] = []
  await page.route('**/workers/edge-a/models/hub-resolve', async (route) => {
    const { hub } = route.request().postDataJSON()
    sources.push(hub)
    const first = sources.length === 1
    if (first) await gate.promise
    const repo = {
      hub,
      repo_id: first ? 'old/result' : 'new/result',
      license_class: 'unclear',
      variants: [],
      files: [],
    }
    await route.fulfill({ json: { data: { repos: [repo] } } })
  })
  await page.goto('/admin/workers/edge-a?view=models&tab=hub')
  await page.getByLabel('仓库 ID', { exact: true }).fill('audio')
  const resolve = page.getByRole('button', { name: '解析仓库' })
  const firstRequest = page.waitForRequest('**/workers/edge-a/models/hub-resolve')
  await resolve.click()
  await expect.poll(() => sources).toEqual(['modelscope'])
  await page.getByRole('radio', { name: 'Hugging Face' }).click()
  await page.getByRole('radio', { name: 'ModelScope' }).click()
  await resolve.click()
  await expect(page.getByRole('heading', { name: 'new/result' })).toBeVisible()
  gate.resolve()
  // A browser may abort the request or complete its intercepted response. Neither may replace the active result.
  const late = await (await firstRequest).response()
  if (late) await late.finished()
  await expect(page.getByRole('heading', { name: 'new/result' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'old/result' })).toHaveCount(0)
  await page.getByRole('radio', { name: 'Hugging Face' }).click()
  await expect(page.getByRole('heading', { name: 'new/result' })).toHaveCount(0)
  expect(sources).toEqual(['modelscope', 'modelscope'])
})

const installedModels = ['alpha', 'beta'].map((model_id) => ({
  worker_id: local.id,
  engine_id: 'audio.cpp',
  model_id,
  display_name: model_id,
  install_state: 'ready',
  selection_policy: 'auto',
  vram_state: 'idle',
  disk_bytes: 1024,
  defaults_json: { default_voice: 'original', extension: { revision: 1 } },
  updated_at: 1,
  capabilities: { supported_purposes: ['audio_speech'], builtin_voices: [], languages: [] },
}))

for (const commit_state of ['committed', 'unknown']) {
  test(`model settings ${commit_state} preserve the draft until a successful GET`, async ({ page }) => {
    await openWorkers(page)
    let writes = 0
    let unavailable = true
    await page.route('**/workers/edge-a/models', (route) =>
      writes && unavailable
        ? route.fulfill({ status: 503, json: { code: 'STORAGE_ERROR', message: 'Unavailable' } })
        : route.fulfill({
            json: {
              data: writes
                ? [
                    {
                      ...installedModels[0],
                      display_name: 'Verified',
                      defaults_json: { default_voice: 'fresh', extension: { revision: 2 } },
                    },
                  ]
                : installedModels,
            },
          }),
    )
    await page.route('**/workers/edge-a/models/audio.cpp/alpha', (route) => {
      writes++
      if (writes === 2) {
        expect(route.request().postDataJSON()).toMatchObject({
          display_name: 'New',
          defaults_json: { default_voice: 'fresh', extension: { revision: 2 } },
        })
        return route.fulfill({ json: { data: { ...installedModels[0], display_name: 'New' } } })
      }
      expect(route.request().postDataJSON()).toMatchObject({ display_name: 'Draft' })
      return route.fulfill({
        status: 500,
        json: { code: 'INTERNAL_ERROR', commit_state, message: 'Check state', retryable: false },
      })
    })
    await page.goto('/admin/workers/edge-a?view=models')
    await page.locator('[data-installed-model-id="alpha"]').getByRole('button', { name: '配置' }).click()
    const input = page.locator('#worker-model-display-name')
    await input.fill('Draft')
    const save = page.getByRole('button', { name: '保存更改' })
    await save.click()
    const verify = page.getByRole('button', { name: '核实并刷新' })
    await expect(verify).toBeVisible({ timeout: 15000 })
    await expect(save).toBeDisabled()
    await expect(input).toHaveValue('Draft')
    unavailable = false
    await verify.click()
    await expect(input).toHaveValue('Verified')
    await expect(save).toBeDisabled()
    await input.fill('New')
    await expect(save).toBeEnabled()
    expect(writes).toBe(1)
    await save.click()
    await expect(input).toBeHidden()
    expect(writes).toBe(2)
  })
}

test('model uninstall replaces conflict blockers when a new target is confirmed', async ({ page }) => {
  await openWorkers(page)
  await page.route('**/workers/edge-a/models', (route) => route.fulfill({ json: { data: installedModels } }))
  await page.route('**/workers/edge-a/models/audio.cpp/*', (route) => {
    const model = new URL(route.request().url()).pathname.split('/').pop()
    return route.fulfill({
      status: 409,
      json: {
        code: 'resource_in_use',
        message: 'In use',
        commit_state: 'none',
        retryable: false,
        blockers: [{ kind: 'route', id: `route-${model}`, label: `route-${model}` }],
      },
    })
  })
  await page.goto('/admin/workers/edge-a?view=models')
  for (const id of ['alpha', 'beta']) {
    await page.locator(`[data-installed-model-id="${id}"]`).getByRole('button', { name: '卸载' }).click()
    const dialog = page.getByRole('alertdialog')
    await expect(dialog).toContainText(`确认卸载 ${id}`)
    await dialog.getByRole('button', { name: '卸载', exact: true }).click()
    const conflict = page.getByRole('alertdialog', { name: `无法卸载 ${id}` })
    await expect(conflict).toContainText(`route-${id}`)
    if (id === 'beta') await expect(conflict).not.toContainText('route-alpha')
    await page.keyboard.press('Escape')
    await expect(dialog).toHaveCount(0)
  }
})

for (const [target, betaFinished] of [
  ['alpha', false],
  ['beta', false],
  ['beta', true],
] as const) {
  test(`download terminal frame for alpha isolates ${target} cancellation, beta finished: ${betaFinished}`, async ({
    page,
  }) => {
    await openWorkers(page)
    const frame = Promise.withResolvers<void>()
    const jobs = ['alpha', 'beta'].map((id) => ({
      id,
      worker_id: local.id,
      engine_id: 'audio.cpp',
      worker_model_id: id,
      status: 'running',
      updated_at: 1,
      downloaded_bytes: 0,
      total_bytes: 20,
    }))
    await page.route('**/workers/edge-a/model-downloads', (route) => route.fulfill({ json: { data: jobs } }))
    await page.route(
      '**/workers/events**',
      async (route) => {
        await frame.promise
        const payload = {
          worker_id: local.id,
          job_id: 'alpha',
          timestamp_ms: 100,
          finished: { outcome: { status: 'cancelled' } },
        }
        await route.fulfill({
          contentType: 'text/event-stream',
          body: `event: model_download\ndata: ${JSON.stringify(payload)}\n\n`,
        })
      },
      { times: 1 },
    )
    await page.goto('/admin/workers/edge-a?view=models&tab=downloads')
    await page.locator(`[data-download-job-id="${target}"]`).getByRole('button', { name: '取消' }).click()
    const dialog = page.getByRole('alertdialog')
    await expect(dialog).toContainText(`确认取消下载 ${target}`)
    const read = page.waitForResponse('**/workers/edge-a/model-downloads')
    jobs[0].status = 'cancelled'
    if (betaFinished) jobs[1].status = 'completed'
    frame.resolve()
    await read
    if (target === 'alpha' || betaFinished) await expect(dialog).toHaveCount(0)
    else await expect(dialog).toContainText('确认取消下载 beta')
  })
}

test('a cancelled storage preview cannot unlock or replace the next scan, and cleanup can retry', async ({ page }) => {
  await openWorkers(page)
  const first = Promise.withResolvers<void>()
  const second = Promise.withResolvers<void>()
  let scans = 0
  let cleanups = 0
  const path = '**/workers/edge-a/storage/gc'
  await page.route(path, async (route) => {
    const { dry_run } = route.request().postDataJSON()
    if (dry_run) {
      const current = ++scans
      await (current === 1 ? first : second).promise
      await route.fulfill({
        json: { data: { reclaimed_bytes: 120, removed_blob_count: current * 11, removed_staging_dirs: 0 } },
      })
    } else if (++cleanups === 1) {
      await route.fulfill({ json: { data: { error: { message: 'Cleanup unavailable' } } } })
    } else
      await route.fulfill({ json: { data: { reclaimed_bytes: 120, removed_blob_count: 22, removed_staging_dirs: 0 } } })
  })
  await page.goto('/admin/workers/edge-a?view=models')
  const open = page.getByRole('button', { name: '存储清理' })
  const dialog = page.getByRole('alertdialog')
  const run = dialog.getByRole('button', { name: '立即清理' })
  await open.click()
  await expect.poll(() => scans).toBe(1)
  await page.keyboard.press('Escape')
  await open.click()
  await expect.poll(() => scans).toBe(2)
  const late = page.waitForResponse(path)
  first.resolve()
  await (await late).finished()
  await expect(run).toBeDisabled()
  second.resolve()
  await expect(dialog.getByText('22', { exact: true })).toBeVisible()
  await run.click()
  await expect(dialog.getByRole('alert')).toHaveText('存储清理未完成，请稍后重试。')
  const detail = dialog.getByText('Cleanup unavailable')
  await expect(detail).toBeHidden()
  await dialog.getByText('技术详情').click()
  await expect(detail).toBeVisible()
  await expect(dialog.getByText('22', { exact: true })).toBeVisible()
  await run.click()
  await expect(dialog).toHaveCount(0)
  expect(cleanups).toBe(2)
})

test('hub keeps custom model IDs through file selection and memory/license confirmations', async ({ page }) => {
  await openWorkers(page)
  const variants = ['model.gguf', 'voices.json'].map((filename) => ({
    filename,
    size_bytes: 1024,
    checksum: { kind: 'sha256', sha256: 'a'.repeat(64) },
    hardware_fit: { tier: 'insufficient_memory', estimated_vram_bytes: 8192, available_memory_bytes: 4096 },
  }))
  const repo = {
    hub: 'modelscope',
    repo_id: 'org/repo',
    license_class: 'non_commercial',
    files: [],
    variants,
    model_source_key: 'modelscope:org/repo@main',
    license_id: 'cc-by-nc-4.0',
  }
  await page.route('**/workers/edge-a/models/hub-resolve', (route) =>
    route.fulfill({ json: { data: { repos: [repo] } } }),
  )
  const attempts: unknown[] = []
  const licenses: unknown[] = []
  const permission = Promise.withResolvers<void>()
  await page.route('**/workers/edge-a/models/license-acceptances', async (route) => {
    licenses.push(route.request().postDataJSON())
    await permission.promise
    await route.fulfill({ json: { data: {} } })
  })
  await page.route('**/workers/edge-a/model-downloads', async (route) => {
    if (route.request().method() !== 'POST') return route.fallback()
    attempts.push(route.request().postDataJSON())
    if (attempts.length === 1)
      return route.fulfill({
        status: 412,
        json: {
          code: 'license_acceptance_required',
          error: 'License required',
          params: {
            model_source_key: repo.model_source_key,
            license_id: repo.license_id,
            license_class: repo.license_class,
          },
        },
      })
    if (attempts.length === 2) return route.fulfill({ status: 400, json: { error: 'Queue unavailable' } })
    await route.fulfill({
      json: {
        data: {
          id: 'job-a',
          worker_id: local.id,
          engine_id: 'audio.cpp',
          worker_model_id: 'custom-a',
          status: 'queued',
          updated_at: 1700000000000,
          downloaded_bytes: 0,
          total_bytes: 2048,
        },
      },
    })
  })
  await page.goto('/admin/workers/edge-a?view=models&tab=hub')
  await page.getByLabel('仓库 ID', { exact: true }).fill('org/repo')
  await page.getByRole('button', { name: '解析仓库' }).click()
  const id = page.getByLabel('节点模型 ID', { exact: true })
  await id.fill('custom-a')
  await page.getByRole('checkbox', { name: /voices.json/ }).click()
  await expect(id).toHaveValue('custom-a')
  await page.getByRole('button', { name: '下载所选文件' }).click()
  expect(attempts).toHaveLength(0)
  await page.getByRole('button', { name: '仍要下载' }).click()
  const license = page.getByRole('dialog', { name: '确认模型许可协议' })
  await license.getByRole('checkbox').click()
  const accept = license.getByRole('button', { name: '同意并下载' })
  await accept.click()
  await expect.poll(() => licenses.length).toBe(1)
  await page.keyboard.press('Escape')
  await expect(accept).toBeDisabled()
  permission.resolve()
  await expect(license.getByRole('alert').filter({ hasText: '请求失败' })).toBeVisible()
  await accept.click()
  await expect(page.getByRole('tab', { name: /下载队列/ })).toHaveAttribute('aria-selected', 'true')
  expect(licenses).toEqual([{ model_source_key: repo.model_source_key, license_id: repo.license_id }])
  expect(attempts).toHaveLength(3)
  expect(attempts[0]).toMatchObject({
    worker_model_id: 'custom-a',
    files: [{ file_key: 'model.gguf' }, { file_key: 'voices.json' }],
  })
  expect(attempts[1]).toEqual(attempts[0])
  expect(attempts[2]).toEqual(attempts[0])
})

for (const locale of ['zh-CN', 'en-US'] as const) {
  test.describe(`text retrieval ${locale}`, () => {
    test.use({ locale })
    const node = locale === 'en-US' ? { ...remote, connection_state: 'online' as const } : local
    const path = `/admin/workers/${node.id}`
    const api = `**/workers/${node.id}`
    const embedding = {
      worker_id: node.id,
      engine_id: 'llama.cpp',
      model_id: 'dense',
      install_state: 'ready',
      selection_policy: 'auto',
      disk_bytes: 1234,
      vram_state: 'idle',
      defaults_json: {},
      capabilities: {
        supported_purposes: ['embedding'],
        languages: [],
        builtin_voices: [],
        extra: { space_id: 'space-A', dimensions: 1024, pooling: 'cls', max_input_tokens: 8192 },
      },
    }
    test('route editor restricts retrieval to matching worker destinations, including existing models', async ({
      page,
    }) => {
      await openWorkers(page, [node], node.id)
      await page.route(`${api}/models`, (route) =>
        route.fulfill({
          json: {
            data: [
              embedding,
              {
                ...embedding,
                engine_id: 'audio.cpp',
                model_id: 'voice',
                capabilities: { supported_purposes: ['audio_speech'] },
              },
              { ...embedding, model_id: 'stale', install_state: 'unavailable' },
            ],
          },
        }),
      )
      await page.goto('/admin/models/new')
      await page.locator('#route-purpose').click()
      await expect(page.getByRole('option', { name: /文本重排|Text Reranking/ })).toBeVisible()
      await page.getByRole('option', { name: /文本向量化|Text Embedding/ }).click()
      await page.getByRole('button', { name: /添加请求目标|Add destination/ }).click()
      const dialog = page.getByRole('dialog')
      await expect(dialog.getByRole('radio', { name: /供应商|Provider/ })).toHaveCount(0)
      await dialog.getByRole('combobox', { name: /节点模型|Worker model/ }).click()
      await expect(page.getByRole('option', { name: /voice|stale/ })).toHaveCount(0)
      await page.getByRole('option', { name: /dense/ }).click()
      await expect(page.locator('[data-slot="worker-model-summary"]')).toContainText('1024')
    })

    test('desktop restricts offline text packages to stopped Linux x64 sidecars', async ({ page }) => {
      const imports: unknown[] = []
      let running = true
      await page.exposeFunction('__desktopWorker', (command: string, request: unknown) => {
        if (command === 'import_desktop_worker_offline_package') {
          imports.push(request)
          return { version: 'v1' }
        }
        return {
          enabled: running,
          process_state: running ? 'running' : 'stopped',
          worker_id: running ? local.id : null,
          runtime_root: '/runtime',
          installed_core_version: 'v1',
          log_path: '/logs',
          consecutive_crash_count: 0,
          disk_usage_breakdown: {
            worker_core: 5,
            engine_audio: 10,
            engine_llama: 0,
            iris_bundle: 0,
            models: 100,
            worker_state: 1,
          },
        }
      })
      await page.route('**/api/v1/auth/state', (route) =>
        route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
      )
      await installDesktop(page, { locale, state: { status: 'ready', stage: 'desktop', warnings: [] } })
      const host = { ...local, os: 'linux', arch: 'x86_64' }
      await openWorkers(page, [host, { ...remote, os: 'linux', arch: 'x86_64' }])
      const open = page.getByRole('button', { name: /导入离线包|Import offline package/ })
      const dialog = page.getByRole('dialog')
      const text = dialog.getByRole('radio', { name: /文本检索引擎|Text retrieval engine/ })
      const submit = dialog.getByRole('button', { name: /校验并导入|Verify & import/ })
      const archive = dialog.locator('#offline-import-archive')
      await page.goto('/admin/workers/edge?view=settings')
      await expect(page.locator('#worker-edit-tags')).toBeVisible()
      await expect(open).toHaveCount(0)
      await page.goto('/admin/workers/edge-a?view=settings')
      const openPurge = page.locator('[data-slot="open-purge-dialog-btn"]')
      const confirmPurge = page.locator('[data-slot="confirm-worker-storage-purge-btn"]')
      await openPurge.click()
      await page.locator('#purge-scope-engine_llama').click()
      await expect(confirmPurge).toBeDisabled()
      await expect(page.locator('[data-slot="worker-storage-purge-stop-warning"]')).toContainText(
        /停用本地节点|Disable the local node/,
      )
      await page.keyboard.press('Escape')
      await open.click()
      await text.click()
      await archive.fill('/tmp/runtime.tar.gz')
      await expect(dialog).toContainText(
        /停用本地节点，等待本地组件停止|Disable the local node and wait for the local component to stop/,
      )
      await expect(submit).toBeDisabled()
      running = false
      await page.reload()
      await openPurge.click()
      await page.locator('#purge-scope-engine_llama').click()
      await expect(confirmPurge).toBeEnabled()
      await page.keyboard.press('Escape')
      await open.click()
      await archive.fill('/tmp/wrong.tar.gz')
      await text.click()
      await expect(archive).toHaveValue('')
      await dialog.getByRole('combobox').click()
      await expect(page.getByRole('option', { name: /CUDA|Metal|Vulkan/ })).toHaveCount(0)
      await page.getByRole('option', { name: 'CPU' }).click()
      await archive.fill('/tmp/runtime.tar.gz')
      await submit.click()
      await expect(dialog).toHaveCount(0)
      expect(imports).toEqual([
        expect.objectContaining({ package_kind: 'engine_llama', variant: 'cpu', archive_path: '/tmp/runtime.tar.gz' }),
      ])
      host.arch = 'aarch64'
      await page.reload()
      await open.click()
      await expect(text).toHaveCount(0)
    })

    test('switching engines and nodes discards pending results and keeps old workers on audio', async ({ page }) => {
      const other = node.id === local.id ? { ...remote, connection_state: 'online' as const } : local
      await openWorkers(page, [node, other], node.id)
      const gate = Promise.withResolvers<void>()
      await page.route(`${api}/models/hub-resolve`, async (route) => {
        await gate.promise
        await route.fulfill({
          json: { data: { repos: [{ hub: 'modelscope', repo_id: 'old/result', variants: [], files: [] }] } },
        })
      })
      await page.goto(`${path}?view=models&tab=hub`)
      await page.getByRole('radio', { name: 'llama.cpp' }).click()
      await page.locator('#hub-repo-id').fill('org/text')
      const pending = page.waitForRequest(`${api}/models/hub-resolve`)
      const resolve = page.getByRole('button', { name: /解析仓库|Resolve Repository/ })
      await resolve.click()
      await pending
      await page.getByRole('radio', { name: 'audio.cpp' }).click()
      await page.getByRole('radio', { name: 'llama.cpp' }).click()
      await expect(resolve).toBeEnabled()
      gate.resolve()
      const late = await (await pending).response()
      if (late) await late.finished()
      await expect(page.getByRole('heading', { name: 'old/result' })).toHaveCount(0)
      await page.goto(`/admin/workers/${other.id}?view=models&tab=hub`)
      await expect(page.locator('#hub-repo-id')).toHaveValue('')
      await expect(page.getByRole('radio', { name: 'llama.cpp' })).toBeDisabled()
      await expect(page.getByRole('radio', { name: 'audio.cpp' })).toBeChecked()
      await expect(page.getByText(/不支持文本检索|does not support text retrieval/)).toBeVisible()
    })

    test('drifted routes and worker failures show recovery actions rather than ready status', async ({ page }) => {
      await openWorkers(page, [node], node.id)
      const changed = Promise.withResolvers<void>()
      let drifted = false
      await page.route(
        '**/api/v1/workers/events**',
        async (route) => {
          await changed.promise
          drifted = true
          const payload = { worker_id: node.id, models: [embedding], timestamp_ms: 1797264200000 }
          await route.fulfill({
            contentType: 'text/event-stream',
            body: `event: worker_models_changed\ndata: ${JSON.stringify(payload)}\n\n`,
          })
        },
        { times: 1 },
      )
      await page.route('**/api/v1/models', (route) =>
        route.fulfill({
          json: {
            data: routePage([
              {
                model_id: 'index-a',
                purpose: 'embedding',
                targets: [
                  {
                    id: 'drift',
                    backend_kind: 'worker',
                    worker_id: node.id,
                    engine_id: 'llama.cpp',
                    model: 'dense',
                    priority: 1,
                    enabled: true,
                    purpose_mismatch: drifted,
                  },
                ],
              },
            ]),
          },
        }),
      )
      await page.route(`${api}/tasks**`, (route) =>
        route.fulfill({
          json: {
            data: {
              items: [
                {
                  id: 'rank-1',
                  kind: 'inference_task',
                  route_purpose: 'rerank',
                  engine_id: 'llama.cpp',
                  status: 'failed',
                  error_code: 'oom',
                  active: false,
                  timestamp_ms: 1700000000000,
                },
              ],
              has_more: false,
            },
          },
        }),
      )
      await page.goto(`${path}?view=routes`)
      await expect(page.getByRole('row').filter({ hasText: 'index-a' })).toBeVisible()
      changed.resolve()
      await expect(page.getByRole('row').filter({ hasText: 'index-a' })).toContainText(
        /恢复原副本|restore the original replica/,
      )
      await page.goto(`${path}?view=tasks`)
      const row = page.getByRole('row').filter({ hasText: 'rank-1' })
      await expect(row).toContainText(/文本重排|Text Reranking/)
      await expect(row).toContainText(/释放资源|Free up resources/)
    })

    test('component preflight, rollback and uninstall blockers stay scoped to llama.cpp', async ({ page }) => {
      await openWorkers(page, [node], node.id)
      const components = installedComponents()
      await page.route(`${api}/components`, (route) =>
        route.fulfill({ json: { data: { worker_id: node.id, components } } }),
      )
      const engine = `${api}/components/engine-llama`
      await page.route(`${engine}/preflight`, (route) => {
        const passed = route.request().postDataJSON().variant === 'cpu'
        return route.fulfill({
          json: {
            data: {
              passed,
              component_id: 'engine-llama',
              os: 'linux',
              arch: 'x86_64',
              available_disk_bytes: 1024 ** 3,
              detected_backends: ['cpu'],
              recommended_variant: 'cpu',
              checks: [{ code: 'llama_build', severity: passed ? 'ok' : 'error', message: 'probe' }],
            },
          },
        })
      })
      const event = Promise.withResolvers<void>()
      await page.route(
        '**/api/v1/workers/events**',
        async (route) => {
          await event.promise
          const payload = {
            worker_id: node.id,
            job_id: 'switch',
            component_id: 'engine-llama',
            timestamp_ms: Date.now(),
            finished: {
              status: 'failed',
              error: { code: 'execution_failed', message: 'Probe failed', details: { rolled_back: true } },
            },
          }
          await route.fulfill({
            contentType: 'text/event-stream',
            body: `event: component_job\ndata: ${JSON.stringify(payload)}\n\n`,
          })
        },
        { times: 1 },
      )
      await page.route(`${engine}/install`, (route) => route.fulfill({ json: { data: { job_id: 'switch' } } }))
      await page.route(
        `${engine}/install`,
        (route) =>
          route.fulfill({
            status: 412,
            json: {
              code: 'component_preflight_failed',
              message: 'Recheck failed',
              commit_state: 'none',
              retryable: false,
              params: { passed: false, available_disk_bytes: 1 },
            },
          }),
        { times: 1 },
      )
      await page.route(`${engine}?*`, (route) => {
        expect(route.request().postData()).toBeNull()
        expect(new URL(route.request().url()).searchParams.get('drain_mode')).toBe('graceful')
        return route.fulfill({
          status: 409,
          json: {
            code: 'resource_in_use',
            error: 'In use',
            params: { blockers: [{ kind: 'route', id: 'index-a', label: 'index-a' }] },
          },
        })
      })
      await page.goto(path)
      const audio = page.locator('[data-component-id="engine-audio"]')
      const llama = page.locator('[data-component-id="engine-llama"]')
      await expect(audio).toContainText('audio.cpp')
      await expect(llama).toContainText('llama.cpp')
      await llama.getByRole('radio', { name: 'CUDA' }).click()
      const check = llama.getByRole('button', { name: /环境检查|Check environment/ })
      await check.click()
      await expect(llama).toContainText(/驱动|driver/)
      const upgrade = llama.getByRole('button', { name: /升级|Upgrade/ })
      await llama.getByRole('radio', { name: 'CPU' }).click()
      await expect(llama).not.toContainText(/驱动|driver/)
      await expect(upgrade).toBeDisabled()
      await check.click()
      await upgrade.click()
      await expect(check).toBeEnabled()
      await expect(upgrade).toBeDisabled()
      await expect(llama).not.toContainText(/恢复旧版本|rolled back/)
      await check.click()
      await upgrade.click()
      event.resolve()
      await expect(llama.getByRole('alert')).toContainText(/恢复旧版本|rolled back/)
      await expect(audio.getByRole('alert')).toHaveCount(0)
      await llama.getByRole('button', { name: /卸载|Uninstall/ }).click()
      await page
        .getByRole('alertdialog')
        .getByRole('button', { name: /卸载|Uninstall/ })
        .click()
      await expect(page.getByText('index-a', { exact: true })).toBeVisible()
    })

    test('local model failures separate safe diagnostics and retry only unfinished imports', async ({ page }) => {
      await openWorkers(page, [node], node.id)
      const zh = locale === 'zh-CN'
      const imports: string[] = []
      const candidates = ['dense', 'second'].map((id) => ({
        engine_id: 'llama.cpp',
        suggested_model_id: id,
        files: [`/models/${id}.gguf`],
        total_bytes: 1234,
        warnings: [],
      }))
      const existing = { ...embedding, model_id: 'existing' }
      await page.route(`${api}/models`, (route) =>
        route.fulfill({ json: { data: imports.length ? [existing, embedding] : [existing] } }),
      )
      await page.route(`${api}/models/probe-local`, (route) => {
        const path = route.request().postDataJSON().path
        const error =
          path === '/invalid'
            ? { code: 'invalid_input', message: 'unsupported architecture' }
            : path === '/unknown'
              ? { code: 'future_error', message: 'Authorization: private-diagnostic' }
              : undefined
        return route.fulfill({ json: { data: { candidates: error ? [] : candidates, error } } })
      })
      await page.route(`${api}/models/import-local`, (route) => {
        const id = route.request().postDataJSON().worker_model_id
        imports.push(id)
        const data =
          imports.length === 2
            ? { error: { code: 'oom', message: 'allocation failed' } }
            : { model: { ...embedding, model_id: id } }
        return route.fulfill({ json: { data } })
      })
      await page.goto(`${path}?view=models`)
      await expect(page.locator('[data-installed-model-id="existing"]')).toBeVisible()
      await page.getByRole('button', { name: /本地导入|Import Local/ }).click()
      const dialog = page.getByRole('dialog')
      const input = dialog.locator('#worker-import-path')
      const probe = dialog.getByRole('button', { name: /探测路径|Probe path/ })
      const alert = dialog.getByRole('alert')
      const details = dialog.locator('details')
      await dialog.getByRole('radio', { name: 'llama.cpp' }).click()
      await input.fill('/invalid')
      await probe.click()
      await expect(alert).toHaveText(
        zh
          ? '请选择通过引擎验证的向量化或重排 GGUF 模型，不支持普通文本生成模型。'
          : 'Select an embedding or reranking GGUF verified by the engine. General text generation models are not supported.',
      )
      await expect(details).toHaveJSProperty('open', false)
      await details.locator('summary').click()
      await expect(details.getByText('invalid_input: unsupported architecture')).toBeVisible()
      await input.fill('/unknown')
      await expect(details).toHaveCount(0)
      await expect(alert).toHaveCount(0)
      await probe.click()
      await expect(alert).toHaveText(zh ? '请求失败' : 'Request failed')
      await expect(dialog).not.toContainText('private-diagnostic')
      await input.fill('/models')
      await probe.click()
      const submit = dialog.getByRole('button', { name: /导入已选|Import selected/ })
      await submit.click()
      await expect(alert).toHaveText(
        zh
          ? '显存或内存不足，请释放资源或改选更小的变体。'
          : 'Out of VRAM or memory. Free up resources or choose a smaller variant.',
      )
      await expect(details).toHaveJSProperty('open', false)
      await details.locator('summary').click()
      await expect(details.getByText('oom: allocation failed')).toBeVisible()
      await expect(dialog.getByRole('checkbox', { name: 'dense' })).not.toBeChecked()
      await submit.click()
      await expect(dialog).toHaveCount(0)
      expect(imports).toEqual(['dense', 'second', 'second'])
    })

    test('probe, import and bind keep purpose, engine and compatibility metadata together', async ({ page }) => {
      await openWorkers(page, [node], node.id)
      const models = ['logit', 'yes_probability'].map((score_kind) => ({
        ...embedding,
        model_id: score_kind,
        capabilities: {
          ...embedding.capabilities,
          supported_purposes: ['rerank'],
          extra: { space_id: `rank-${score_kind}`, score_kind, pooling: 'rank', max_input_tokens: 512 },
        },
      }))
      let imported = false
      await page.route(`${api}/models`, (route) =>
        route.fulfill({ json: { data: imported ? [embedding, ...models] : models } }),
      )
      await page.route('**/api/v1/models', (route) =>
        route.fulfill({
          json: {
            data: routePage([
              { model_id: 'index-a', purpose: 'embedding', targets: [] },
              { model_id: 'score-b', purpose: 'rerank', targets: [] },
              { model_id: 'speech-c', purpose: 'audio_speech', targets: [] },
            ]),
          },
        }),
      )
      const files = ['/models/dense.gguf']
      await page.route(`${api}/models/probe-local`, (route) =>
        route.fulfill({
          json: {
            data: {
              candidates: [
                {
                  engine_id: 'llama.cpp',
                  suggested_model_id: 'dense',
                  files,
                  total_bytes: 1234,
                  warnings: [],
                  capabilities: embedding.capabilities,
                },
              ],
            },
          },
        }),
      )
      await page.route(`${api}/models/import-local`, (route) => {
        imported = true
        return route.fulfill({ json: { data: { model: embedding } } })
      })
      await page.goto(`${path}?view=models`)
      await expect(page.locator('[data-installed-model-id="logit"]')).toContainText(
        locale === 'zh-CN' ? /原始/ : /Raw relevance score/,
      )
      await expect(page.locator('[data-installed-model-id="yes_probability"]')).toContainText(
        locale === 'zh-CN' ? /概率/ : /Relevance probability/,
      )
      await page.getByRole('button', { name: /本地导入|Import Local/ }).click()
      const dialog = page.getByRole('dialog')
      await dialog.locator('#worker-import-path').fill(files[0])
      const llama = dialog.getByRole('radio', { name: 'llama.cpp' })
      await llama.click()
      const probe = dialog.getByRole('button', { name: /探测路径|Probe path/ })
      const req = page.waitForRequest(`${api}/models/probe-local`)
      await probe.click()
      expect((await req).postDataJSON()).toEqual({ engine_id: 'llama.cpp', path: files[0] })
      await expect(dialog).toContainText('1024')
      await dialog.getByRole('radio', { name: 'audio.cpp' }).click()
      await expect(dialog).not.toContainText('1024')
      await llama.click()
      await probe.click()
      const submit = page.waitForRequest(`${api}/models/import-local`)
      await dialog.getByRole('button', { name: /导入已选|Import selected/ }).click()
      expect((await submit).postDataJSON()).toMatchObject({
        engine_id: 'llama.cpp',
        worker_model_id: 'dense',
        source_paths: files,
      })
      const dense = page.locator('[data-installed-model-id="dense"]')
      await expect(dense).toContainText('8192')
      await expect(dense).toContainText('space-A')
      await expect(dense).toContainText(locale === 'zh-CN' ? '文本向量化' : 'Text Embedding')
      await dense.getByRole('button', { name: /绑定路由|Bind to Route/ }).click()
      await dialog.locator('#worker-bind-route').click()
      await expect(page.getByText('index-a', { exact: true })).toBeVisible()
      await expect(page.getByText('score-b')).toHaveCount(0)
      await expect(page.getByText('speech-c')).toHaveCount(0)
      await page.getByText('index-a', { exact: true }).click()
      await page.route('**/api/v1/models/actions/bind', (route) =>
        route.fulfill({ json: { data: { model_id: route.request().postDataJSON().route_id } } }),
      )
      await page.route(
        '**/api/v1/models/actions/bind',
        (route) => route.fulfill({ status: 400, json: { code: 'ROUTE_SPACE_MISMATCH', error: 'Wrong variant' } }),
        { times: 1 },
      )
      await dialog.getByRole('button', { name: /确认绑定|Bind model/ }).click()
      await expect(dialog.getByRole('alert')).toContainText(/重建索引|rebuild the index/)
      const bind = page.waitForRequest('**/api/v1/models/actions/bind')
      await dialog.getByRole('button', { name: /确认绑定|Bind model/ }).click()
      expect((await bind).postDataJSON()).toMatchObject({
        backend_kind: 'worker',
        worker_id: node.id,
        engine_id: 'llama.cpp',
        model: 'dense',
        route_id: 'index-a',
        purpose: 'embedding',
      })
      await expect(dialog).toHaveCount(0)
      const rank = page.locator('[data-installed-model-id="yes_probability"]')
      await rank.getByRole('button', { name: /绑定路由|Bind to Route/ }).click()
      await dialog.locator('#worker-bind-route').click()
      await expect(page.getByRole('option', { name: /index-a|speech-c/ })).toHaveCount(0)
      await page.getByRole('option', { name: /score-b/ }).click()
      const bindRank = page.waitForRequest('**/api/v1/models/actions/bind')
      await dialog.getByRole('button', { name: /确认绑定|Bind model/ }).click()
      expect((await bindRank).postDataJSON()).toMatchObject({
        engine_id: 'llama.cpp',
        model: 'yes_probability',
        purpose: 'rerank',
        route_id: 'score-b',
      })
      await expect(dialog).toHaveCount(0)
    })

    test('Hub discards results on engine change and sends one GGUF to the selected engine', async ({ page }) => {
      await openWorkers(page, [node], node.id)
      const variants = ['first.gguf', 'second.gguf'].map((filename) => ({
        filename,
        size_bytes: 1024,
        checksum: { kind: 'sha256', sha256: 'a'.repeat(64) },
        hardware_fit: { tier: 'recommended', estimated_vram_bytes: 8192 },
      }))
      const license = {
        model_source_key: 'modelscope:org/text@main',
        license_id: 'cc-by-nc-4.0',
        license_class: 'non_commercial',
      }
      const repo = { hub: 'modelscope', repo_id: 'org/text', ...license, files: [], variants }
      await page.route(`${api}/models/hub-resolve`, (route) => route.fulfill({ json: { data: { repos: [repo] } } }))
      await page.route(`${api}/models/card`, (route) =>
        route.fulfill({
          json: {
            data: {
              ...repo,
              tasks: [],
              languages: [],
              builtin_voices: [],
              sanitized_markdown: 'Text retrieval GGUF',
              hardware_fit: variants[0].hardware_fit,
            },
          },
        }),
      )
      let accepted = false
      await page.route(`${api}/models/license-acceptances`, (route) => {
        accepted = route.request().postDataJSON().model_source_key === license.model_source_key
        return route.fulfill({ json: { data: {} } })
      })
      await page.route(`${api}/model-downloads`, (route) => {
        if (route.request().method() === 'GET') return route.fulfill({ json: { data: [] } })
        if (!accepted)
          return route.fulfill({
            status: 412,
            json: { code: 'license_acceptance_required', error: 'License required', params: license },
          })
        return route.fulfill({
          json: {
            data: {
              ...route.request().postDataJSON(),
              worker_id: node.id,
              id: 'job-text',
              status: 'queued',
              downloaded_bytes: 0,
              updated_at: 1700000000000,
            },
          },
        })
      })
      await page.goto(`${path}?view=models&tab=hub`)
      await page.locator('#hub-repo-id').fill('org/text')
      const resolve = page.getByRole('button', { name: /解析仓库|Resolve Repository/ })
      await resolve.click()
      const first = page.getByRole('checkbox', { name: /first.gguf/ })
      await expect(first).toBeChecked()
      await page.getByRole('radio', { name: 'llama.cpp' }).click()
      await expect(first).toHaveCount(0)
      const query = page.waitForRequest(`${api}/models/hub-resolve`)
      await resolve.click()
      expect((await query).postDataJSON()).toMatchObject({ engine_id: 'llama.cpp' })
      const card = page.waitForRequest(`${api}/models/card`)
      await page.getByRole('button', { name: /模型卡片|Model Card/ }).click()
      expect((await card).postDataJSON()).toMatchObject({ engine_id: 'llama.cpp', repo_id: repo.repo_id })
      await expect(page.getByRole('dialog')).toContainText('Text retrieval GGUF')
      await page.keyboard.press('Escape')
      await page.getByRole('checkbox', { name: /second.gguf/ }).click()
      await expect(first).not.toBeChecked()
      const download = page.waitForRequest(`${api}/model-downloads`)
      await page.getByRole('button', { name: /下载所选文件|Download Selected/ }).click()
      const payload = (await download).postDataJSON()
      expect(payload).toMatchObject({ engine_id: 'llama.cpp', files: [{ file_key: 'second.gguf' }] })
      const gate = page.getByRole('dialog', { name: /确认模型许可协议|Accept Model License/ })
      await gate.getByRole('checkbox').click()
      const retry = page.waitForRequest(`${api}/model-downloads`)
      await gate.getByRole('button', { name: /同意并下载|Accept & Download/ }).click()
      expect((await retry).postDataJSON()).toEqual(payload)
      await expect(gate).toHaveCount(0)
      expect(accepted).toBe(true)
    })
  })
}

test('empty worker registry offers enrollment, not search recovery', async ({ page }) => {
  await openWorkers(page, [])
  await expect(page.getByText('暂无已注册的执行节点')).toBeVisible()
  await page.getByRole('button', { name: '添加远程节点' }).click()
  await expect(page.getByRole('dialog')).toBeVisible()
})

async function visitWorkerDetail(page: Page, id: string, suffix = '') {
  await page.evaluate((href) => {
    const link = document.createElement('a')
    link.href = href
    document.body.appendChild(link)
    link.click()
    link.remove()
  }, `/admin/workers/${id}${suffix}`)
}

for (const outcome of ['success', 'committed', 'unknown', 'issue'] as const) {
  const rotate = outcome !== 'issue'
  test(`worker verification ${outcome} ${rotate ? 'successful rotation and failed read' : 'uncertain issue inside dialog'}`, async ({
    page,
  }) => {
    const node = { ...remote, connection_state: 'online' as const }
    await openWorkers(page, [node, { ...local, deployment_mode: 'remote' }])
    let writes = 0
    let offline = false
    await page.route('**/api/v1/workers/edge', (route) =>
      offline
        ? route.fulfill({ status: 500, json: { message: 'Read failed', commit_state: 'none' } })
        : route.fallback(),
    )
    await page.route('**/api/v1/workers/edge/enrollment-tokens', (route) => {
      if (route.request().method() === 'GET') return route.fulfill({ json: { data: routePage([]) } })
      writes++
      offline = true
      return route.fulfill({ status: 500, json: { message: 'Verify', commit_state: 'unknown' } })
    })
    await page.route('**/api/v1/workers/edge/credentials/rotate', (route) => {
      writes++
      offline = true
      if (outcome !== 'success')
        return route.fulfill({ status: 500, json: { message: 'Verify', commit_state: outcome } })
      return route.fulfill({ json: { data: { credential: { key_id: 'rotated', status: 'active' } } } })
    })
    await page.goto('/admin/workers/edge?view=settings')
    const label = rotate ? '轮换凭据' : '签发令牌'
    const action = page
      .locator(rotate ? '#worker-credentials' : '#worker-enrollment-tokens')
      .getByRole('button', { name: label })
    await action.click()
    const dialog = page.getByRole(rotate ? 'alertdialog' : 'dialog')
    await dialog.getByRole('button', { name: label, exact: true }).click()
    const verify = (rotate ? page : dialog).getByRole('button', { name: '核实并刷新' })
    await expect(verify).toBeVisible()
    if (rotate) {
      if (outcome === 'success') await expect(page.getByText(/凭据已轮换，但节点信息刷新失败/).first()).toBeVisible()
      await expect(action).toBeDisabled()
      await visitWorkerDetail(page, local.id, '?view=settings')
      await expect(action).toBeEnabled()
      const failedRead = page.waitForResponse(
        (response) => response.url().endsWith('/workers/edge') && response.status() === 500,
      )
      await visitWorkerDetail(page, node.id, '?view=settings')
      await failedRead
      await expect(action).toBeDisabled()
      await expect(verify).toBeVisible()
    } else await expect(dialog.getByRole('button', { name: label, exact: true })).toBeDisabled()
    offline = false
    await verify.click()
    await expect(verify).toBeHidden()
    expect(writes).toBe(1)
  })
}

test('worker verification delayed drain never overwrites a new detail page', async ({ page }) => {
  const a = { ...remote, connection_state: 'online' as const }
  const b = { ...local, deployment_mode: 'remote' as const }
  const started = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  await openWorkers(page, [a, b])
  await page.route('**/api/v1/workers/edge/drain', async (route) => {
    started.resolve()
    await release.promise
    await route.fulfill({
      json: {
        data: {
          ...a,
          admin_state: 'draining',
          credentials: [],
          active_task_ids: [],
          active_component_job_ids: [],
          active_downloads: [],
          available_capabilities: [],
          capability_slots: [],
        },
      },
    })
  })
  await page.goto('/admin/workers/edge')
  await page.getByRole('button', { name: '停止接收新任务', exact: true }).click()
  await started.promise
  await visitWorkerDetail(page, b.id)
  await expect(page.getByRole('heading', { name: 'Edge A', exact: true }).first()).toBeVisible()
  await visitWorkerDetail(page, a.id)
  await expect(page.getByRole('button', { name: '停止接收新任务', exact: true })).toBeEnabled()
  const refreshed = page.waitForResponse('**/api/v1/workers/edge')
  release.resolve()
  await refreshed
  await expect(page.getByRole('button', { name: '停止接收新任务', exact: true })).toBeEnabled()
  await expect(page.getByText(/已停止接收新任务/)).toHaveCount(0)
})

for (const activate of [true, false]) {
  test(`worker verification quota ${activate ? 'activation' : 'drain'} blocks uncertain replay`, async ({ page }) => {
    const source = { ...local, deployment_mode: activate ? ('managed_sidecar' as const) : ('remote' as const) }
    const target = { ...remote, admin_state: 'disabled' as const }
    if (activate) {
      await page.exposeFunction('__desktopWorker', (command: string) => ({
        enabled: command !== 'disable_desktop_worker',
        process_state: command === 'disable_desktop_worker' ? 'stopped' : 'running',
        worker_id: source.id,
        runtime_root: '/runtime',
        installed_core_version: 'v1',
        log_path: '/logs',
        consecutive_crash_count: 0,
      }))
      await page.route('**/api/v1/auth/state', (route) =>
        route.fulfill({ json: { mode: 'desktop', authenticated: true, setup_authorized: false, username: null } }),
      )
      await installDesktop(page, { locale: 'zh-CN', state: { status: 'ready', stage: 'desktop', warnings: [] } })
    }
    let writes = 0
    await page.route(/\/workers\/[^/]+\/(activate|drain)$/, (route) => {
      writes++
      if (writes === 1)
        return route.fulfill({
          status: 409,
          json: {
            code: 'worker_quota_exceeded',
            message: 'Quota',
            params: { current_online_worker: source, max_online_workers: 1 },
          },
        })
      return route.fulfill({
        status: 500,
        json: { message: 'Verify', commit_state: activate ? 'committed' : 'unknown' },
      })
    })
    await openWorkers(page, [source, target])
    await page.getByRole('button', { name: '“Edge”的更多操作' }).click()
    await page.getByRole('menuitem', { name: '启用', exact: true }).click()
    const dialog = page.locator('[data-slot="worker-quota-switch-dialog"]')
    const action = dialog.getByRole('button', { name: activate ? /停用本地节点/ : /当前节点停止接收新任务/ })
    let offline = true
    await page.route('**/api/v1/workers', (route) =>
      offline
        ? route.fulfill({ status: 500, json: { message: 'Read failed', commit_state: 'none' } })
        : route.fallback(),
    )
    await action.click()
    const verify = dialog.getByRole('button', { name: '核实并刷新' })
    await expect(verify).toBeVisible()
    await expect(action).toBeDisabled()
    offline = false
    await verify.click()
    await expect(verify).toBeHidden()
    expect(writes).toBe(2)
  })
}

test('worker verification from another worker quota dialog uses the pending ID', async ({ page }) => {
  const a = { ...remote, connection_state: 'online' as const }
  const b = { ...local, deployment_mode: 'remote' as const, admin_state: 'disabled' as const }
  const c = { ...a, id: 'edge-c', name: 'Edge C' }
  await openWorkers(page, [a, b, c])
  const failed = new Set<string>()
  const reads: string[] = []
  await page.route(/\/workers\/(edge|edge-a|edge-c)$/, (route) => {
    const path = new URL(route.request().url()).pathname
    reads.push(path)
    if (failed.has(path)) return route.fulfill({ status: 500, json: { message: 'read failed', commit_state: 'none' } })
    return route.fallback()
  })
  await page.route('**/api/v1/workers/*/enrollment-tokens', (route) => route.fulfill({ json: { data: routePage([]) } }))
  await page.route('**/api/v1/workers/*/credentials/rotate', (route) => {
    failed.add(new URL(route.request().url()).pathname.replace('/credentials/rotate', ''))
    return route.fulfill({ status: 500, json: { message: 'Verify', commit_state: 'committed' } })
  })
  await page.route('**/api/v1/workers/edge-a/activate', (route) =>
    route.fulfill({
      status: 409,
      json: {
        code: 'worker_quota_exceeded',
        message: 'Quota',
        params: { current_online_worker: a, max_online_workers: 1 },
      },
    }),
  )
  for (const worker of [a, c]) {
    await visitWorkerDetail(page, worker.id, '?view=settings')
    await expect(page.getByRole('heading', { name: worker.name, exact: true }).first()).toBeVisible()
    await page.locator('#worker-credentials').getByRole('button', { name: '轮换凭据' }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: '轮换凭据' }).click()
    await expect(page.getByRole('button', { name: '核实并刷新' })).toBeVisible()
  }
  await visitWorkerDetail(page, b.id)
  await page.getByRole('button', { name: '启用', exact: true }).click()
  const dialog = page.locator('[data-slot="worker-quota-switch-dialog"]')
  const verify = dialog.getByRole('button', { name: '核实并刷新' })
  await expect(verify).toBeVisible()
  reads.length = 0
  failed.delete('/api/v1/workers/edge')
  await verify.click()
  await expect(verify).toBeHidden()
  expect(reads).toEqual(['/api/v1/workers/edge'])
  await expect(dialog.getByRole('button', { name: '停用当前节点并启用' })).toBeEnabled()
  await page.keyboard.press('Escape')
  await visitWorkerDetail(page, c.id, '?view=settings')
  await expect(page.getByRole('button', { name: '核实并刷新' })).toBeVisible()
})
