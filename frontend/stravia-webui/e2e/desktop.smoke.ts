import { createServer } from 'node:net'
import { createServer as createProvider } from 'node:http'
import { execFile, execFileSync } from 'node:child_process'
import type { AddressInfo } from 'node:net'
import { existsSync } from 'node:fs'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { basename, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'

import { $, browser, expect } from '@wdio/globals'

interface DesktopPortState {
  currentPort: number
  fixedPort: number | null
  mode: 'fixed' | 'fallback' | 'configError'
}

interface DesktopUpdateState {
  phase: 'idle' | 'downloading' | 'downloaded' | 'installing' | 'error'
}

interface CreatedResource {
  id: string
}

interface CreatedRoute extends CreatedResource {
  model_id: string
  purpose: 'inference' | 'image_generation' | 'web_search'
}

async function adminRequest(serverPort: number, path: string, init?: RequestInit): Promise<unknown> {
  const session = (await browser.tauri.execute(({ core }) => core.invoke('get_admin_session'))) as DesktopAdminSession
  const response = await fetch(`http://127.0.0.1:${serverPort}/api/v1${path}`, {
    ...init,
    headers: {
      Authorization: `Bearer ${session.access_token}`,
      ...(init?.body ? { 'content-type': 'application/json' } : {}),
    },
  })
  const text = await response.text()
  if (!response.ok) throw new Error(`${init?.method ?? 'GET'} ${path} failed (${response.status}): ${text}`)
  if (!text) return undefined
  const payload: unknown = JSON.parse(text)
  if (typeof payload !== 'object' || payload === null) {
    throw new Error(`${init?.method ?? 'GET'} ${path} returned an invalid response`)
  }
  return 'data' in payload ? payload.data : undefined
}

function createdResource(value: unknown, label: string): CreatedResource {
  if (typeof value !== 'object' || value === null || !('id' in value) || typeof value.id !== 'string') {
    throw new Error(`${label} response did not include an id`)
  }
  return { id: value.id }
}

function createdRoute(value: unknown): CreatedRoute {
  const resource = createdResource(value, 'Route')
  if (typeof value !== 'object' || value === null || !('model_id' in value) || typeof value.model_id !== 'string') {
    throw new Error('Route response did not include a model_id')
  }
  if (
    !('purpose' in value) ||
    (value.purpose !== 'inference' && value.purpose !== 'image_generation' && value.purpose !== 'web_search')
  ) {
    throw new Error('Route response did not include its configured purpose')
  }
  return { ...resource, model_id: value.model_id, purpose: value.purpose }
}

interface DesktopAdminSession {
  access_token: string
}

async function expectProtectedStatus(port: number, accessToken: string): Promise<void> {
  const url = `http://127.0.0.1:${port}/api/v1/status`
  expect((await fetch(url)).status).toBe(401)
  expect((await fetch(url, { headers: { Authorization: `Bearer ${accessToken}` } })).status).toBe(200)
}

async function expectPortSwitch(previousTimeOrigin: number, port: number): Promise<void> {
  // 端口切换会重载 WebView；旧文档中的异步 IPC 回调会随文档销毁，不能用它轮询切换。
  await browser.waitUntil(
    () =>
      browser.tauri.execute(
        (_tauri, previous) => performance.timeOrigin !== previous && document.readyState === 'complete',
        previousTimeOrigin,
      ),
    { timeout: 10_000, timeoutMsg: 'desktop page did not reload after switching the listener' },
  )
  const state = (await browser.tauri.execute(({ core }) => core.invoke('get_desktop_port_state'))) as DesktopPortState
  expect(state.mode).toBe('fixed')
  expect(state.currentPort).toBe(port)
  expect(state.fixedPort).toBe(port)
  await expect(browser).toHaveUrl(expect.stringContaining('/admin/settings'))
  await expect($('#desktop-fixed-port')).toHaveValue(String(port))
  await expect($('header button[aria-label="Collapse navigation"]')).toBeDisplayed()
}

async function openAdminTask(
  task: 'models' | 'providers' | 'settings' | 'vendor-plugins' | 'reversible-redaction' | 'logs' | 'stats',
): Promise<void> {
  const section = task === 'reversible-redaction' ? 'features' : task
  const link = `nav a[data-sidebar="menu-button"][href="/admin/${section}"]`
  if (!(await $(link).isExisting())) await $('nav a[data-sidebar="menu-button"][href="/admin"]').click()
  await $(link).click()
  if (section === 'features') await $('.shell-main a[href="/admin/reversible-redaction"]').click()
  await expect(browser).toHaveUrl(expect.stringContaining(`/admin/${task}`))
}

async function openSettingsGroup(group: 'general' | 'network' | 'data' | 'advanced'): Promise<void> {
  await openAdminTask('settings')
  await $(`nav[aria-label="Settings sections"] a[href="/admin/settings?view=${group}"]`).click()
  await expect(browser).toHaveUrl(expect.stringContaining(`/admin/settings?view=${group}`))
}

function observationDetails() {
  return $('aside[aria-label="Observation details"], [role="dialog"][data-slot="sheet-content"]')
}

async function refreshDesktop(): Promise<void> {
  const previousTimeOrigin = await browser.execute(() => performance.timeOrigin)
  // 同步求值把结果留在页面全局，刷新会销毁它；原生通道直接返回结果，不依赖旧文档。
  await browser.refresh()
  await browser.waitUntil(
    () =>
      browser.tauri.execute(
        (_tauri, previous) =>
          performance.timeOrigin !== previous &&
          document.readyState === 'complete' &&
          document.querySelector('nav a[data-sidebar="menu-button"][href="/admin"]') !== null,
        previousTimeOrigin,
      ),
    { timeoutMsg: 'desktop refresh did not finish loading the new authenticated document' },
  )
}

async function nativeClipboardMatches(expected: string): Promise<boolean> {
  const normalizedExpected = expected.replaceAll('\r\n', '\n')
  if (process.platform === 'win32') {
    // 原生读取器内比较，避免输出剪贴板内容或测试密钥；只统一 Windows CRLF，不丢弃其他空白。
    const { stdout } = await promisify(execFile)(
      'powershell.exe',
      [
        '-NoProfile',
        '-NonInteractive',
        '-STA',
        '-Command',
        '$ErrorActionPreference = \'Stop\'; $actual = [string](Get-Clipboard -Raw); $expected = $env:STRAVIA_EXPECTED_CLIPBOARD; $actual.Replace("`r`n", "`n") -ceq $expected.Replace("`r`n", "`n")',
      ],
      { windowsHide: true, env: { ...process.env, STRAVIA_EXPECTED_CLIPBOARD: expected } },
    )
    return stdout.trim() === 'True'
  }
  if (process.platform === 'darwin') {
    const { stdout } = await promisify(execFile)('pbpaste', [], { encoding: 'utf8' })
    return stdout.replaceAll('\r\n', '\n') === normalizedExpected
  }
  const candidates: Array<[string, string[]]> = process.env.WAYLAND_DISPLAY
    ? [['wl-paste', ['--no-newline']]]
    : [
        ['xclip', ['-o', '-selection', 'clipboard']],
        ['xsel', ['--clipboard', '--output']],
      ]
  let missingTools = 0
  for (const [command, args] of candidates) {
    try {
      const { stdout } = await promisify(execFile)(command, args, { encoding: 'utf8' })
      return stdout.replaceAll('\r\n', '\n') === normalizedExpected
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
        missingTools += 1
        continue
      }
      return false
    }
  }
  if (missingTools === candidates.length) {
    throw new Error('Native Linux clipboard check requires xclip, xsel, or wl-paste')
  }
  return false
}

// WebKit exposes both responsive layouts to WebDriver, including the hidden controls.
async function visibleResourceControl(selector: string) {
  for (const control of await browser.$$(selector)) {
    if (await control.isDisplayed()) return control
  }
  throw new Error('No visible resource action: ' + selector)
}

async function captureResource(name: string): Promise<void> {
  const output = process.env.RESOURCE_SCREENSHOTS
  if (!output) return
  await mkdir(output, { recursive: true })
  await browser.execute(async () => {
    await document.fonts.ready
    await Promise.allSettled(
      document
        .getAnimations()
        .filter((item) => item.effect?.getTiming().iterations === 1)
        .map((item) => item.finished),
    )
  })
  await browser.saveScreenshot(join(output, 'native-' + name + '.png'))
}

async function unusedPort(): Promise<number> {
  const server = createServer()
  await new Promise<void>((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  const port = (server.address() as AddressInfo).port
  await new Promise<void>((resolve, reject) => {
    server.close((error) => (error ? reject(error) : resolve()))
  })
  return port
}

describe('Stravia desktop smoke', () => {
  before(async () => {
    await browser.tauri.switchWindow('main')
    await $('nav a[data-sidebar="menu-button"][href="/admin"]').waitForExist({ timeout: 180_000 })
  })

  it('keeps resource searches, project visibility and personal controls scoped in the native WebView', async () => {
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const origin = await browser.getUrl()
    const original = await browser.execute(() => {
      const preferences = { 'stravia-locale': 'zh-CN', 'stravia-theme': 'dark', 'stravia-sidebar-state': 'expanded' }
      return Object.entries(preferences).map(([key, value]) => {
        const prior = localStorage.getItem(key)
        localStorage.setItem(key, value)
        return { key, prior }
      })
    })
    const resources: string[] = []
    const create = async (path: string, body: object) => {
      const result = await adminRequest(port, path, { method: 'POST', body: JSON.stringify(body) })
      const resource = path === '/models' ? createdRoute(result) : createdResource(result, path)
      const key = 'model_id' in resource ? String(resource.model_id) : resource.id
      resources.push(path + '/' + encodeURIComponent(key))
      return resource.id
    }
    const search = () => $('.shell-main input[aria-keyshortcuts="/"]')
    try {
      const provider = await create('/providers', {
        name: 'Local Ollama',
        source: {
          type: 'custom',
          vendor: 'custom',
          channel: 'default',
          protocol: 'open-responses',
          base_url: 'https://native-resources.invalid',
        },
        credential: { type: 'none' },
        proxy_mode: 'none',
      })
      let assignedModel: string | undefined
      for (const [id, upstream] of [
        ['atlas', 'legacy'],
        ['boreal', 'internal'],
        ['cinder', 'internal-2'],
        ['delta', 'internal-3'],
        ['echo', 'internal-4'],
        ['fjord', 'internal-5'],
      ] as const) {
        await adminRequest(port, '/providers/' + provider + '/models', {
          method: 'POST',
          body: JSON.stringify({
            model_id: upstream,
            metadata: { id: upstream, modalities: { input: ['text', 'image'], output: ['text'] } },
          }),
        })
        const model = await create('/models', {
          model_id: id,
          display_name: 'Native ' + id,
          purpose: 'inference',
          targets: [{ backend_kind: 'provider', provider_id: provider, model: upstream }],
        })
        if (id === 'atlas') assignedModel = model
      }
      const project = await create('/projects', { name: 'Studio', allow_all_models: false, model_ids: [assignedModel] })
      await browser.url(new URL('/projects', origin).href)
      await search().setValue('studio')
      const directory = await $('.shell-main a[href="/projects/' + project + '/models"]')
      await expect(directory).toBeDisplayedInViewport()
      await captureResource('projects')
      await directory.click()
      await expect($('.shell-main article[aria-label="Native atlas"]')).toBeDisplayed()
      await expect($('.shell-main')).not.toHaveText(expect.stringContaining('boreal'))
      await expect($('.shell-main a[href^="/admin/models/"]')).not.toExist()
      await captureResource('project-models')
      await browser.back()
      await expect(search()).toHaveValue('studio')

      await openAdminTask('providers')
      await search().setValue('ollama')
      await expect($('.shell-main')).toHaveText(expect.stringContaining('Local Ollama'))
      const local = await visibleResourceControl('a=Local Ollama')
      await expect(local).toBeDisplayedInViewport()
      await expect($('.shell-main')).not.toHaveText(expect.stringContaining('额度'))
      await captureResource('providers')
      await local.click()
      await $('a=成本').click()
      await expect($('.shell-main')).toHaveText(expect.stringContaining('成本方式'))
      await expect($('.shell-main a[href*="view=allowance"]')).not.toExist()
      await expect($('nav a[href="/admin/allowances"]')).toHaveText('额度')
      await captureResource('providers-no-quota')

      await openAdminTask('models')
      await expect($('.shell-main')).toHaveText(expect.stringContaining('Native boreal'))
      await expect($('.shell-main')).not.toHaveText(expect.stringContaining('legacy'))
      await expect($('.shell-main header [role="status"]')).toHaveText('共 6 项')
      await captureResource('models')
      await search().setValue('Ollama legacy')
      await expect($('.shell-main')).not.toHaveText(expect.stringContaining('Native boreal'))
      await $('.shell-main button[aria-label="筛选"]').click()
      await $('[role="dialog"] button[aria-label="支持图片 1"]').click()
      await $('button=查看 1 项').click()
      await $('[role="dialog"] button[aria-label="支持图片 1"]').waitForDisplayed({ reverse: true })
      const route = '//*[@role="main"]//a[@href="/admin/models/atlas" and contains(.,"Native atlas")]'
      const edit = await visibleResourceControl(route)
      await expect(edit).toBeDisplayedInViewport()
      await captureResource('models-filter')
      await (await visibleResourceControl('.shell-main button[aria-label="复制完整值"]')).click()
      await browser.waitUntil(() => nativeClipboardMatches('atlas'), {
        timeoutMsg: 'client ID did not reach the native clipboard',
      })
      await edit.click()
      await expect($('#route-model-id')).toHaveValue('atlas')
      await expect($('.shell-main')).toHaveText(expect.stringContaining('legacy'))
      await browser.back()
      await expect(search()).toHaveValue('Ollama legacy')
      await expect($('button[aria-label="支持图片 1"]')).toHaveAttribute('aria-pressed', 'true')
      await expect(await visibleResourceControl(route)).toBeDisplayedInViewport()

      await $('button[aria-label="个人菜单"]').click()
      await $('a[href="/account"]').click()
      await expect($('#desktop-launch-at-login')).toBeEnabled()
      await expect($('#credentials')).not.toExist()
      await expect($('#desktop-fixed-port')).not.toExist()
      await $('//*[text()="已复制到剪贴板。"]').waitForDisplayed({ reverse: true })
      await captureResource('account')
      await openAdminTask('settings')
      await $('.shell-main a[href="/admin/settings?view=network"]').click()
      await expect($('#desktop-fixed-port')).toBeEnabled()
      await $('#client h2').scrollIntoView()
      await expect($('#client h2')).toBeDisplayedInViewport()
      await captureResource('settings')
    } finally {
      await browser.execute((preferences) => {
        for (const { key, prior } of preferences) {
          if (prior === null) localStorage.removeItem(key)
          else localStorage.setItem(key, prior)
        }
      }, original)
      for (const path of resources.reverse()) await adminRequest(port, path, { method: 'DELETE' })
      await browser.url(origin)
      await $('nav a[data-sidebar="menu-button"][href="/admin"]').waitForExist()
    }
  })

  it('creates an image route through the real editor and enforces Core purpose errors', async () => {
    await browser.execute(() => localStorage.setItem('stravia-locale', 'en-US'))
    await refreshDesktop()
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const suffix = Date.now().toString(36)
    const modelId = `native-purpose-${suffix}`
    const provider = createdResource(
      await adminRequest(port, '/providers', {
        method: 'POST',
        body: JSON.stringify({
          name: `Native purpose ${suffix}`,
          source: {
            type: 'custom',
            vendor: 'custom',
            channel: 'default',
            protocol: 'open-responses',
            base_url: 'https://native-purpose.invalid',
          },
          credential: { type: 'none' },
          proxy_mode: 'none',
        }),
      }),
      'Provider',
    )
    let route: CreatedRoute | undefined
    try {
      for (const [id, output] of [
        ['dual', ['text', 'image']],
        ['vision', ['text']],
      ] as const) {
        await adminRequest(port, `/providers/${provider.id}/models`, {
          method: 'POST',
          body: JSON.stringify({ model_id: id, metadata: { id, modalities: { input: ['text', 'image'], output } } }),
        })
      }
      const session = (await browser.tauri.execute(({ core }) =>
        core.invoke('get_admin_session'),
      )) as DesktopAdminSession
      const invalidRequests = [
        { targets: [{ backend_kind: 'provider', provider_id: provider.id, model: 'vision' }] },
        { purpose: null, targets: [{ backend_kind: 'provider', provider_id: provider.id, model: 'vision' }] },
        { purpose: 'audio', targets: [{ backend_kind: 'provider', provider_id: provider.id, model: 'vision' }] },
        {
          purpose: 'image_generation',
          targets: [{ backend_kind: 'provider', provider_id: provider.id, model: 'vision' }],
        },
      ]
      for (const input of invalidRequests) {
        // Fetch inside the actual WebView using its native authenticated management listener.
        const rejected = await browser.execute(
          async (port, token, input, modelId) => {
            const response = await fetch(`http://127.0.0.1:${port}/api/v1/models`, {
              method: 'POST',
              headers: { Authorization: `Bearer ${token}`, 'content-type': 'application/json' },
              body: JSON.stringify({ model_id: modelId, ...input }),
            })
            return { status: response.status, body: await response.text() }
          },
          port,
          session.access_token,
          input,
          modelId,
        )
        if (input.purpose === 'image_generation') {
          expect(rejected.status).toBe(400)
          const error = JSON.parse(rejected.body) as {
            code: string
            params: { provider_id: string; model_id: string; purpose: string }
          }
          expect(error.code).toBe('ROUTE_PURPOSE_MISMATCH')
          expect(error.params.provider_id).toBe(provider.id)
          expect(error.params.model_id).toBe('vision')
          expect(error.params.purpose).toBe('image_generation')
        } else {
          expect(rejected.status).toBeGreaterThanOrEqual(400)
          expect(rejected.status).toBeLessThan(500)
        }
      }
      const { items: routesAfterRejection } = (await adminRequest(port, '/models')) as { items: { model_id: string }[] }
      expect(routesAfterRejection.some((route) => route.model_id === modelId)).toBe(false)
      const editorUrl = new URL('/admin/models/new', await browser.getUrl())
      editorUrl.searchParams.set('provider', provider.id)
      editorUrl.searchParams.set('model', 'dual')
      await browser.url(editorUrl.href)
      await $('#route-model-id').waitForDisplayed()
      await expect($('[data-slot="target-card"][data-enabled="true"]')).toHaveText(expect.stringContaining('dual'))
      await expect($('[data-slot="target-card"][data-enabled="true"]')).toHaveText(
        expect.stringContaining(`Native purpose ${suffix}`),
      )
      await expect($('#route-purpose')).toHaveText('Inference')
      await $('#route-model-id').setValue(modelId)
      await $('#route-purpose').click()
      await browser.keys('ArrowDown')
      await expect($('//*[@role="option" and normalize-space()="Image Generation"]')).toBeDisplayed()
      await browser.keys('Image')
      await browser.keys('Enter')
      await expect($('#route-purpose')).toHaveText('Image Generation')
      await $('button=Save model').click()
      await browser.waitUntil(async () => new URL(await browser.getUrl()).pathname === '/admin/models', {
        timeoutMsg: 'native route editor did not finish saving the image generation purpose',
      })
      route = createdRoute(await adminRequest(port, `/models/${encodeURIComponent(modelId)}`))
      expect(route.purpose).toBe('image_generation')
      await expect($('.shell-main')).toHaveText(expect.stringContaining(modelId))
      const routeLink = await visibleResourceControl(
        `//*[@role="main"]//a[@href="/admin/models/${encodeURIComponent(modelId)}" and normalize-space()="${modelId}"]`,
      )
      await routeLink.click()
      await $('#route-purpose').waitForDisplayed()
      await expect($('#route-purpose')).toHaveText('Image Generation')
    } finally {
      const modelsLink = await $('nav a[data-sidebar="menu-button"][href="/admin/models"]')
      if (await modelsLink.isExisting()) {
        await modelsLink.click()
        const discard = await $('button=Discard changes')
        if (await discard.isDisplayed()) await discard.click()
      }
      if (route) await adminRequest(port, `/models/${encodeURIComponent(route.model_id)}`, { method: 'DELETE' })
      await adminRequest(port, `/providers/${provider.id}`, { method: 'DELETE' })
    }
  })

  it('switches and closes real selected scopes and zero-output diagnostics through native authenticated HTTP', async () => {
    await browser.execute(() => localStorage.setItem('stravia-locale', 'en-US'))
    await refreshDesktop()
    await browser.tauri.switchWindow('main')
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const suffix = Date.now().toString(36)
    const models = [`native-rejected-a-${suffix}`, `native-rejected-b-${suffix}`]
    const upstream = createProvider((request, response) => {
      if (request.method === 'GET' && request.url?.endsWith('/models')) {
        response.writeHead(200, { 'content-type': 'application/json' })
        response.end(
          JSON.stringify({
            object: 'list',
            data: [{ id: 'synthetic', object: 'model', created: 1, owned_by: 'synthetic' }],
          }),
        )
        return
      }
      let text = ''
      request.on('data', (chunk) => {
        text += chunk.toString()
      })
      request.on('end', () => {
        const payload = JSON.parse(text) as { stream?: boolean; messages: Array<{ content: string }> }
        if (payload.stream) {
          response.writeHead(200, { 'content-type': 'text/event-stream' })
          const chunk = (delta: object, finish_reason: string | null, usage?: object) => ({
            id: 'native-synthetic',
            object: 'chat.completion.chunk',
            created: 1,
            model: 'synthetic',
            choices: [{ index: 0, delta, finish_reason }],
            ...(usage ? { usage } : {}),
          })
          response.end(
            `data: ${JSON.stringify(chunk({ role: 'assistant', content: payload.messages.at(-1)?.content }, null))}\n\ndata: ${JSON.stringify(chunk({}, 'stop', { prompt_tokens: 600, completion_tokens: 12000, total_tokens: 12600 }))}\n\ndata: [DONE]\n\n`,
          )
          return
        }
        response.writeHead(200, { 'content-type': 'application/json' })
        response.end(
          JSON.stringify({
            id: 'native-synthetic',
            object: 'chat.completion',
            created: 1,
            model: 'synthetic',
            choices: [
              {
                index: 0,
                message: { role: 'assistant', content: payload.messages.at(-1)?.content },
                finish_reason: 'stop',
              },
            ],
            usage: { prompt_tokens: 600, completion_tokens: 12000, total_tokens: 12600 },
          }),
        )
      })
    })
    await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
    const upstreamPort = (upstream.address() as AddressInfo).port
    let serviceId: string | undefined
    let modelId: string | undefined
    let projectId: string | undefined
    let keyId: string | undefined
    try {
      const service = createdResource(
        await adminRequest(port, '/providers', {
          method: 'POST',
          body: JSON.stringify({
            name: `Native observation provider ${suffix}`,
            source: {
              type: 'custom',
              vendor: 'custom',
              channel: 'default',
              protocol: 'openai-compatible',
              base_url: `http://127.0.0.1:${upstreamPort}`,
            },
            credential: { type: 'api_key', value: 'synthetic-only' },
            vendor_options: {},
          }),
        }),
        'Provider',
      )
      serviceId = service.id
      await adminRequest(port, `/providers/${service.id}/models`, {
        method: 'POST',
        body: JSON.stringify({
          model_id: 'synthetic',
          metadata: { name: 'Native observation model', modalities: { input: ['text'], output: ['text'] } },
        }),
      })
      const route = createdRoute(
        await adminRequest(port, '/models', {
          method: 'POST',
          body: JSON.stringify({
            model_id: `native-observation-${suffix}`,
            purpose: 'inference',
            display_name: 'Native observation',
            targets: [{ backend_kind: 'provider', provider_id: service.id, model: 'synthetic' }],
          }),
        }),
      )
      modelId = route.model_id
      const project = createdResource(
        await adminRequest(port, '/projects', {
          method: 'POST',
          body: JSON.stringify({
            name: `Native observation ${suffix}`,
            allow_all_models: false,
            model_ids: [route.id],
          }),
        }),
        'Project',
      )
      projectId = project.id
      const key = (await adminRequest(port, '/api-keys', {
        method: 'POST',
        body: JSON.stringify({ name: `Native observation ${suffix}`, project_id: project.id }),
      })) as { id: string; key: string }
      keyId = key.id
      const members: Array<{ id: string; content: string }> = []
      for (const content of ['Native selected A', 'Native selected B']) {
        const response = await fetch(`http://127.0.0.1:${port}/v1/chat/completions`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', Authorization: `Bearer ${key.key}` },
          body: JSON.stringify({ model: `native-observation-${suffix}`, messages: [{ role: 'user', content }] }),
        })
        expect(response.ok).toBe(true)
        let id: string | undefined
        await browser.waitUntil(
          async () => {
            const forest = (await adminRequest(
              port,
              `/observations/interactions?start_at=${Date.now() - 60_000}&end_at=${Date.now() + 60_000}&limit=30&model=${route.id}`,
            )) as { roots: Array<{ interactions: Array<{ id: string; status: string }> }> }
            id = forest.roots
              .flatMap((root) => root.interactions)
              .find((item) => item.status === 'completed' && !members.some((previous) => previous.id === item.id))?.id
            return Boolean(id)
          },
          { timeoutMsg: 'Native inference did not persist its completed observation' },
        )
        members.push({ id: id!, content })
      }
      // 页面外写入夹具后重新加载，避免复用启动时的空统计缓存。
      await refreshDesktop()
      await browser.tauri.switchWindow('main')
      await browser.maximizeWindow()
      await browser.url(new URL(`/projects/${encodeURIComponent(project.id)}/chat`, await browser.getUrl()).href)
      await expect($('#chat-key')).toHaveText(expect.stringContaining(`Native observation ${suffix}`))
      await expect($('button[aria-label="Model and reasoning effort"]')).toHaveText(
        expect.stringContaining('Native observation'),
      )
      await expect($('#chat-message')).toBeEnabled()
      // 真实原生宿主使用刚完成的本地调用，不以浏览器桩响应代替 IPC 统计与绘图。
      await openAdminTask('stats')
      const section = await $('[aria-labelledby="latency-trend-title"]')
      await section.waitForExist()
      const chart = await section.$('[aria-label="Latency and speed chart"]')
      await chart.waitForExist()
      await chart.scrollIntoView({ block: 'center' })
      await expect(chart).toBeDisplayed()
      await expect(chart.$('[aria-label="Time to first token axis"]')).toBeDisplayed()
      await expect(chart.$('[aria-label="TPS axis"]')).toBeDisplayed()
      const styles = await browser.execute(() => {
        const chart = document.querySelector('[aria-label="Latency and speed chart"]')!
        const first = chart.querySelector('[aria-label="Time to first token"]')!
        const tps = chart.querySelector('[aria-label="TPS"]')!
        return { first: getComputedStyle(first).strokeDasharray, tps: getComputedStyle(tps).strokeDasharray }
      })
      expect(styles.first).toBe('none')
      expect(styles.tps).not.toBe('none')
      // 嵌入式驱动的指针移动依赖前台焦点；在真实 WebView 发送事件，不扩展窗口权限。
      await browser.execute(() => {
        const svg = document.querySelector('[aria-label="Latency and speed chart"] svg')!
        const bounds = svg.getBoundingClientRect()
        svg.dispatchEvent(
          new PointerEvent('pointermove', {
            bubbles: true,
            pointerType: 'mouse',
            clientX: bounds.x + bounds.width / 2,
            clientY: bounds.y + bounds.height / 2,
          }),
        )
      })
      await expect($('[role="tooltip"]')).toBeDisplayed()
      // 真实请求的首 Token 延迟可能不足一秒；校验两项的数值与各自单位。
      await expect($('[role="tooltip"]')).toHaveText(
        expect.stringMatching(/Time to first token\s*\d[\d,]*(?:\.\d+)? (?:ms|s)\s*TPS\s*\d[\d,]*(?:\.\d+)? tok\/s/),
      )
      await openAdminTask('logs')
      await $('button[aria-label="Load and show all chains"]').waitForEnabled()
      // 默认筛选按总轮次数过滤（min_runs = 2）；清除筛选以展示单轮本地观测节点。
      await $('button*=Filters').click()
      const filters = await $('[role="dialog"][data-slot="sheet-content"]')
      await filters.waitForExist()
      await filters.$('button=Clear filters').click()
      await filters.$('button=Apply filters').click()
      await filters.waitForExist({ reverse: true })
      await browser.execute(() => {
        const scopes: Array<{ id: string; status?: number; sse: boolean; aborted: boolean }> = []
        const original = window.fetch.bind(window)
        Object.assign(window, { nativeObservationScopes: scopes })
        window.fetch = (input, init) => {
          const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
          const id = /\/observations\/interactions\/([^/]+)\/live(?:\?|$)/.exec(url)?.[1]
          const result = original(input, init)
          if (!id) return result
          const scope = { id, sse: false, aborted: false, status: undefined as number | undefined }
          scopes.push(scope)
          const signal = init?.signal ?? (input instanceof Request ? input.signal : undefined)
          signal?.addEventListener('abort', () => (scope.aborted = true), { once: true })
          return result.then((response) => {
            scope.status = response.status
            scope.sse = response.headers.get('content-type')?.includes('text/event-stream') ?? false
            return response
          })
        }
      })
      let previous: { id: string; content: string } | undefined
      for (const content of ['Native selected A', 'Native selected B']) {
        const selected = members.find((member) => member.content === content)
        expect(selected).toBeDefined()
        await $('button[aria-label="Load and show all chains"]').click()
        const node = await $(`.svelte-flow__node[data-id="${selected!.id}"] h3`)
        await node.waitForExist()
        await node.click()
        const reopened = await observationDetails()
        await expect(reopened.$('[role="log"][aria-label="Conversation"]')).toHaveText(expect.stringContaining(content))
        await browser.waitUntil(
          () =>
            browser.execute((id) => {
              const scopes = (
                window as unknown as {
                  nativeObservationScopes: Array<{ id: string; status?: number; sse: boolean; aborted: boolean }>
                }
              ).nativeObservationScopes
              return scopes.some((scope) => scope.id === id && scope.status === 200 && scope.sse && !scope.aborted)
            }, selected!.id),
          { timeoutMsg: 'Native selected scope did not open through authenticated HTTP' },
        )
        if (previous) {
          await expect(reopened.$('[role="log"][aria-label="Conversation"]')).not.toHaveText(
            expect.stringContaining(previous.content),
          )
          await browser.waitUntil(
            () =>
              browser.execute((id) => {
                const scopes = (
                  window as unknown as { nativeObservationScopes: Array<{ id: string; aborted: boolean }> }
                ).nativeObservationScopes
                return scopes.some((scope) => scope.id === id && scope.aborted)
              }, previous!.id),
            { timeoutMsg: 'Switching the native selection did not abort the previous actual HTTP body scope' },
          )
        }
        previous = selected
      }
      const selectedDetails = await observationDetails()
      await selectedDetails.$('button[aria-label="Close"]').click()
      await browser.waitUntil(
        () =>
          browser.execute(() => {
            const scopes = (window as unknown as { nativeObservationScopes: Array<{ aborted: boolean }> })
              .nativeObservationScopes
            return scopes.every((scope) => scope.aborted)
          }),
        { timeoutMsg: 'Closing the native inspector did not abort its actual HTTP body scope' },
      )
      await expect(selectedDetails).not.toExist()
      for (const model of models) {
        const response = await fetch(`http://127.0.0.1:${port}/v1/responses`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', Authorization: `Bearer ${key.key}` },
          body: JSON.stringify({ model, input: 'isolated native synthetic request' }),
        })
        expect(response.ok).toBe(false)
      }
      await browser.waitUntil(
        async () => {
          const failures = (await adminRequest(
            port,
            `/observations/client-errors?start_at=${Date.now() - 60_000}&end_at=${Date.now() + 60_000}&limit=30`,
          )) as { items: Array<{ model: string | null }> }
          return models.every((model) => failures.items.some((item) => item.model === model))
        },
        { timeoutMsg: 'Native rejected requests did not persist both diagnostic records' },
      )
      await openAdminTask('logs')
      await $('button=Client Errors').click()
      for (const model of models) {
        const row = await $(`//tr[contains(normalize-space(), "${model}")]`)
        await row.$('button').click()
        const inspector = await observationDetails()
        await expect(inspector).toHaveText(expect.stringContaining(model))
        await inspector.$('button[aria-label="Close"]').click()
        await expect(inspector).not.toExist()
      }
    } finally {
      upstream.closeAllConnections()
      if (upstream.listening)
        await new Promise<void>((resolve, reject) => upstream.close((error) => (error ? reject(error) : resolve())))
      if (keyId) await adminRequest(port, `/api-keys/${keyId}`, { method: 'DELETE' })
      if (projectId) await adminRequest(port, `/projects/${projectId}`, { method: 'DELETE' })
      if (modelId) await adminRequest(port, `/models/${modelId}`, { method: 'DELETE' })
      if (serviceId) await adminRequest(port, `/providers/${serviceId}`, { method: 'DELETE' })
    }
  })

  it('uses the docked chat composer, effort overlay and original image input in the actual WebView', async () => {
    await browser.execute(() => localStorage.setItem('stravia-locale', 'en-US'))
    await browser.refresh()
    await browser.tauri.switchWindow('main')
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const suffix = Date.now().toString(36)
    const upstreamInputs: unknown[] = []
    const upstream = createProvider((request, response) => {
      let body = ''
      request.on('data', (chunk) => {
        body += chunk.toString()
      })
      request.on('end', () => {
        if (request.method !== 'POST' || !request.url?.endsWith('/responses')) {
          response.writeHead(404)
          response.end()
          return
        }
        const input = JSON.parse(body) as { input: unknown }
        upstreamInputs.push(input.input)
        const output = [
          {
            type: 'message',
            id: 'native-answer',
            role: 'assistant',
            status: 'completed',
            content: [{ type: 'output_text', text: 'Native original image received', annotations: [] }],
          },
        ]
        // Exercise the same complete Responses lifecycle as the real Server
        // image proof, including the text deltas consumed by streaming clients.
        const result = {
          id: 'native-image-response',
          object: 'response',
          created_at: Math.floor(Date.now() / 1000),
          status: 'completed',
          model: 'native-visual',
          output,
          usage: {
            input_tokens: 17,
            output_tokens: 9,
            total_tokens: 26,
            input_tokens_details: { cached_tokens: 0 },
            output_tokens_details: { reasoning_tokens: 0 },
          },
          error: null,
          incomplete_details: null,
          tools: [],
          tool_choice: 'auto',
          parallel_tool_calls: true,
          store: false,
          completed_at: Math.floor(Date.now() / 1000),
          previous_response_id: null,
          instructions: null,
          truncation: 'disabled',
          text: { format: { type: 'text' }, verbosity: 'medium' },
          top_p: 1,
          presence_penalty: 0,
          frequency_penalty: 0,
          top_logprobs: 0,
          temperature: 1,
          reasoning: { effort: null, summary: 'auto' },
          max_output_tokens: null,
          max_tool_calls: null,
          background: false,
          service_tier: 'auto',
          metadata: {},
          safety_identifier: null,
          prompt_cache_key: null,
        }
        const message = output[0]
        const content = message.content[0]
        const events = [
          {
            type: 'response.created',
            response: { ...result, status: 'in_progress', completed_at: null, output: [], usage: null },
          },
          {
            type: 'response.output_item.added',
            output_index: 0,
            item: { ...message, status: 'in_progress', content: [] },
          },
          {
            type: 'response.content_part.added',
            output_index: 0,
            content_index: 0,
            item_id: message.id,
            part: { ...content, text: '' },
          },
          {
            type: 'response.output_text.delta',
            output_index: 0,
            content_index: 0,
            item_id: message.id,
            delta: content.text,
          },
          {
            type: 'response.output_text.done',
            output_index: 0,
            content_index: 0,
            item_id: message.id,
            text: content.text,
          },
          { type: 'response.content_part.done', output_index: 0, content_index: 0, item_id: message.id, part: content },
          { type: 'response.output_item.done', output_index: 0, item: message },
          { type: 'response.completed', response: result },
        ]
        response.writeHead(200, { 'content-type': 'text/event-stream' })
        response.end(
          events
            .map(
              (event, sequence_number) =>
                `event: ${event.type}\ndata: ${JSON.stringify({ ...event, sequence_number })}\n\n`,
            )
            .join(''),
        )
      })
    })
    await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
    let serviceId: string | undefined
    let routeId: string | undefined
    let projectId: string | undefined
    let keyId: string | undefined
    try {
      const service = createdResource(
        await adminRequest(port, '/providers', {
          method: 'POST',
          body: JSON.stringify({
            name: `Native chat service ${suffix}`,
            source: {
              type: 'custom',
              vendor: 'custom',
              channel: 'default',
              protocol: 'open-responses',
              base_url: `http://127.0.0.1:${(upstream.address() as AddressInfo).port}`,
            },
            credential: { type: 'api_key', value: 'synthetic-only' },
            vendor_options: {},
          }),
        }),
        'Provider',
      )
      serviceId = service.id
      await adminRequest(port, `/providers/${service.id}/models`, {
        method: 'POST',
        body: JSON.stringify({
          model_id: 'native-visual',
          metadata: {
            name: 'Native visual',
            modalities: { input: ['text', 'image'], output: ['text'] },
            reasoning_efforts: ['low', 'high'],
          },
        }),
      })
      const route = createdRoute(
        await adminRequest(port, '/models', {
          method: 'POST',
          body: JSON.stringify({
            model_id: `native-chat-${suffix}`,
            purpose: 'inference',
            display_name: `Native chat ${suffix}`,
            targets: [{ backend_kind: 'provider', provider_id: service.id, model: 'native-visual' }],
          }),
        }),
      )
      routeId = route.model_id
      const project = createdResource(
        await adminRequest(port, '/projects', {
          method: 'POST',
          body: JSON.stringify({ name: `Native chat ${suffix}`, allow_all_models: false, model_ids: [route.id] }),
        }),
        'Project',
      )
      projectId = project.id
      const keyName = `Native chat Key ${suffix}`
      keyId = createdResource(
        await adminRequest(port, '/api-keys', {
          method: 'POST',
          body: JSON.stringify({ name: keyName, project_id: project.id }),
        }),
        'Key',
      ).id
      await browser.url(new URL(`/projects/${encodeURIComponent(project.id)}/chat`, await browser.getUrl()).href)
      await browser.tauri.switchWindow('main')
      await $('#chat-key').waitForExist()
      await $('#chat-key').click()
      await browser.keys('ArrowDown')
      await expect($(`//*[@role="option" and contains(normalize-space(), "${keyName}")]`)).toBeDisplayed()
      await browser.keys(keyName)
      await browser.keys('Enter')
      await expect($('#chat-key')).toHaveText(expect.stringContaining(keyName))
      await $('button[aria-label="Model and reasoning effort"]').click()
      // 唯一候选自动选中，面板默认停在强度层；从模型名进入列表并用键盘确认后回到强度层。
      await expect($('[role="slider"]')).toBeDisplayed()
      await $('//button[starts-with(normalize-space(), "Model:")]').click()
      await expect($(`//*[@role="option" and contains(normalize-space(), "Native chat ${suffix}")]`)).toBeDisplayed()
      await browser.keys('Enter')
      await expect($('[role="slider"]')).toBeDisplayed()
      await browser.keys('Escape')
      await expect($('button[aria-label="Model and reasoning effort"]')).toHaveText(
        expect.stringContaining(`Native chat ${suffix}`),
      )
      const base64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a9l8AAAAASUVORK5CYII='
      await browser.execute((encoded) => {
        const clipboard = new DataTransfer()
        clipboard.items.add(
          new File([Uint8Array.from(atob(encoded), (character) => character.charCodeAt(0))], 'native.png', {
            type: 'image/png',
          }),
        )
        document
          .querySelector('textarea')!
          .dispatchEvent(new ClipboardEvent('paste', { clipboardData: clipboard, bubbles: true }))
      }, base64)
      await expect($('img[alt="native.png"]')).toBeDisplayed()
      await expect($('button[aria-label="Send"]')).toBeDisabled()
      await $('#chat-message').setValue('Native screenshot question')
      await $('button[aria-label="Send"]').click()
      await expect($('article[aria-label="Assistant response"]')).toHaveText(
        expect.stringContaining('Native original image received'),
      )
      expect(JSON.stringify(upstreamInputs)).toContain(`data:image/png;base64,${base64}`)
      await refreshDesktop()
      await expect($('article[aria-label="Your message"] img[alt="native.png"]')).toBeDisplayed()
      await expect($('button[aria-label="Add images"]')).toBeDisplayed()
      const geometry = await browser.execute(() => {
        const message = document.querySelector('#chat-message')!.getBoundingClientRect()
        const main = document.querySelector('.shell-main')!.getBoundingClientRect()
        return { top: message.top, bottom: message.bottom, mainBottom: main.bottom }
      })
      expect(geometry.bottom).toBeLessThanOrEqual(geometry.mainBottom)
      expect(geometry.top).toBeGreaterThan(geometry.mainBottom / 2)
      await mkdir(resolve(import.meta.dirname, '../../../target/test-results/chat-presentation'), { recursive: true })
      await browser.saveScreenshot(
        resolve(import.meta.dirname, '../../../target/test-results/chat-presentation/desktop.png'),
      )
    } finally {
      if (keyId) await adminRequest(port, `/api-keys/${keyId}`, { method: 'DELETE' })
      if (projectId) await adminRequest(port, `/projects/${projectId}`, { method: 'DELETE' })
      if (routeId) await adminRequest(port, `/models/${routeId}`, { method: 'DELETE' })
      if (serviceId) await adminRequest(port, `/providers/${serviceId}`, { method: 'DELETE' })
      upstream.closeAllConnections()
      await new Promise<void>((resolve, reject) => upstream.close((error) => (error ? reject(error) : resolve())))
    }
  })

  it('imports a local Wasm component through native-authenticated desktop management', async () => {
    await browser.execute(() => {
      localStorage.setItem('stravia-locale', 'en-US')
      localStorage.setItem('stravia-sidebar-state', 'expanded')
    })
    await refreshDesktop()
    await browser.tauri.switchWindow('main')
    await openAdminTask('vendor-plugins')
    const component = fileURLToPath(new URL('../../../target/vendor-test-fixtures/lifecycle-v1.wasm', import.meta.url))
    await $('input[type="file"][accept*="application/wasm"]').waitForExist()
    const contents = await readFile(component)
    // 嵌入式驱动不支持文件路径发送；分块传递真实文件，避免超过其 JSON 请求体上限。
    for (let offset = 0; offset < contents.length; offset += 256 * 1024) {
      await browser.execute(
        (encoded, name) => {
          const input = document.querySelector<HTMLInputElement>('input[type="file"][accept*="application/wasm"]')
          if (!input) throw new Error('Plugin file input is missing')
          const previous = input.files?.item(0)
          const bytes = Uint8Array.from(atob(encoded), (character) => character.charCodeAt(0))
          const files = new DataTransfer()
          files.items.add(new File(previous ? [previous, bytes] : [bytes], name, { type: 'application/wasm' }))
          input.files = files.files
        },
        contents.subarray(offset, offset + 256 * 1024).toString('base64'),
        basename(component),
      )
    }
    await browser.execute(() => {
      const input = document.querySelector<HTMLInputElement>('input[type="file"][accept*="application/wasm"]')
      if (!input) throw new Error('Plugin file input is missing')
      input.dispatchEvent(new Event('change', { bubbles: true }))
    })
    const preview = await $('[role="dialog"]')
    await preview.waitForExist()
    await expect(preview).toHaveText(expect.stringContaining('fixture.lifecycle'))
    await preview.$('button=Apply plugin change').click()
    await preview.waitForExist({ reverse: true })

    const card = await $('//li[.//*[normalize-space()="Lifecycle Contract Fixture"]]')
    await expect(card).toHaveText(expect.stringContaining('1.0.0'))
    await expect(card).toHaveText(expect.stringContaining('Local'))
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const installed = (await adminRequest(port, '/vendor-plugins')) as Array<{
      vendor_id: string
      version: string
      source: string
    }>
    expect(installed.find((plugin) => plugin.vendor_id === 'fixture.lifecycle')).toMatchObject({
      version: '1.0.0',
      source: 'local',
    })
  })

  it('installs a signed marketplace component through the native desktop management UI', async () => {
    const origin = process.env.STRAVIA_TEST_PLUGIN_MARKETPLACE_URL
    if (!origin) throw new Error('Desktop marketplace fixture origin is not configured')
    const url = new URL(origin)
    if (url.protocol !== 'http:' || url.hostname !== '127.0.0.1' || !url.port) {
      throw new Error('Desktop marketplace fixture requires a loopback HTTP origin with a port')
    }
    const fixtureDir = fileURLToPath(new URL('../../../target/vendor-test-fixtures/marketplace/', import.meta.url))
    const catalogName = 'stravia-plugin-catalog.json'
    const catalogBytes = await readFile(join(fixtureDir, catalogName))
    const catalog = JSON.parse(catalogBytes.toString('utf8')) as {
      repository_id: number
      release_tag: string
      releases: Array<{ vendor_id: string; version: string; artifact: { filename: string } }>
    }
    expect(catalog.repository_id).toBe(424242)
    expect(catalog.release_tag).toBe('v2.0.0')
    const component = catalog.releases.find(
      (release) => release.vendor_id === 'fixture.lifecycle' && release.version === '2.0.0',
    )
    if (!component) throw new Error('Signed marketplace catalog does not contain lifecycle v2')
    const assets = new Map<string, Buffer>([
      [catalogName, catalogBytes],
      [`${catalogName}.minisig`, await readFile(join(fixtureDir, `${catalogName}.minisig`))],
      ['stravia-plugin-catalog.pub', await readFile(join(fixtureDir, 'stravia-plugin-catalog.pub'))],
      [component.artifact.filename, await readFile(join(fixtureDir, component.artifact.filename))],
    ])
    const requests: string[] = []
    const repository = { id: 424242, full_name: 'fixture/desktop-market', private: false, mirrored: true }
    const release = {
      id: 1001,
      tag_name: catalog.release_tag,
      html_url: 'https://github.com/fixture/desktop-market/releases/tag/v2.0.0',
      draft: false,
      prerelease: false,
      assets: Array.from(assets, ([name, bytes], index) => ({ id: index + 1, name, size: bytes.length })),
    }
    const upstream = createProvider((request, response) => {
      const path = new URL(request.url ?? '/', origin).pathname
      requests.push(path)
      const json = (value: unknown) => {
        response.setHeader('content-type', 'application/json')
        response.end(JSON.stringify(value))
      }
      if (path === '/api/v1/plugin-repositories/fixture/desktop-market' || path === '/repositories/424242') {
        json(repository)
      } else if (path === '/api/v1/plugin-repositories/fixture/desktop-market/releases') {
        json([release])
      } else {
        const prefix = `/api/v1/plugin-repositories/fixture/desktop-market/releases/${catalog.release_tag}/assets/`
        const bytes = path.startsWith(prefix) ? assets.get(decodeURIComponent(path.slice(prefix.length))) : undefined
        if (bytes) response.end(bytes)
        else {
          response.statusCode = 404
          response.end()
        }
      }
    })
    const listening = Promise.withResolvers<void>()
    upstream.once('error', listening.reject)
    upstream.listen(Number(url.port), url.hostname, listening.resolve)
    await listening.promise
    try {
      await $('button=Plugin sources').click()
      const sources = await $(
        '//*[@data-slot="sheet-content"][.//*[@data-slot="sheet-title" and normalize-space()="Plugin sources"]]',
      )
      await sources.waitForDisplayed()
      await sources.$('button=Add source').click()
      await sources.$('#plugin-source-url').setValue('https://github.com/fixture/desktop-market')
      await sources.$('button=Preview source').click()
      await expect(sources).toHaveText(expect.stringContaining('fixture.lifecycle'))
      await sources.$('button=Trust and add').click()
      // 预览里的仓库名同样是按钮：先等确认完成离开预览，再断言来源已进入列表。
      await sources.$('button=Trust and add').waitForExist({ reverse: true })
      await sources.$('button=fixture/desktop-market').waitForExist()
      const closeSources = await sources.$('[data-slot="sheet-close"]')
      await closeSources.waitForEnabled()
      await closeSources.click()
      await sources.waitForExist({ reverse: true })
      await $('button=Check updates').click()
      const row = await $('//li[@data-resource-row and contains(., "fixture/desktop-market")]')
      await row.waitForExist()
      await expect(row).toHaveText(expect.stringContaining('Will replace Local import'))
      await row.$('button[aria-haspopup="menu"]').click()
      await $('//*[@role="menuitem" and .//*[normalize-space()="Change installation source"]]').click()
      const preview = await $('[role="dialog"]')
      await preview.waitForExist({ timeout: 60_000 })
      await expect(preview).toHaveText(expect.stringContaining('fixture/desktop-market'))
      await expect(preview).toHaveText(expect.stringContaining('2.0.0'))
      await preview.$('button=Install Lifecycle Contract Fixture 2.0.0').click()
      await preview.waitForExist({ reverse: true })
      const serverPort = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
      const installed = (await adminRequest(serverPort, '/vendor-plugins')) as Array<{
        vendor_id: string
        version: string
        source: string
        origin?: { repository_id: number; repository: string; release_tag: string }
      }>
      expect(installed.find((plugin) => plugin.vendor_id === 'fixture.lifecycle')).toMatchObject({
        version: '2.0.0',
        source: 'marketplace',
        origin: { repository_id: 424242, repository: 'fixture/desktop-market', release_tag: 'v2.0.0' },
      })
      expect(requests).toContain(
        `/api/v1/plugin-repositories/fixture/desktop-market/releases/${catalog.release_tag}/assets/${component.artifact.filename}`,
      )
    } finally {
      const closed = Promise.withResolvers<void>()
      upstream.close((error) => (error ? closed.reject(error) : closed.resolve()))
      await closed.promise
    }
  })

  it('removes an existing personal RPM limit through native authenticated settings', async () => {
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const path = '/user-quota/rpm'
    expect((await fetch(`http://127.0.0.1:${port}/api/v1${path}`)).status).toBe(401)
    const original = await adminRequest(port, path)
    try {
      await adminRequest(port, path, { method: 'PUT', body: JSON.stringify({ rpm_limit: 31 }) })
      await openSettingsGroup('general')
      await expect($('#user-limits')).toHaveText(expect.stringContaining('31 RPM'))
      await $('#user-limits button[aria-label="Remove personal RPM limit"]').click()
      await $('[role="alertdialog"] button[data-slot="alert-dialog-action"]').click()
      await expect($('#user-limits')).not.toExist()
      expect(await adminRequest(port, path)).toEqual({ rpm_limit: null })
    } finally {
      await adminRequest(port, path, { method: 'PUT', body: JSON.stringify(original) })
    }
  })

  it('persists the complete client address through native authenticated settings without weakening access checks', async () => {
    await browser.execute(() => {
      localStorage.setItem('stravia-locale', 'en-US')
      localStorage.setItem('stravia-sidebar-state', 'expanded')
    })
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const readArtifact = async () =>
      (await adminRequest(port, '/settings/artifact_settings')) as {
        revision: number
        setting: { key: string; value: { client_base_url: string } }
      }
    const original = await readArtifact()
    const configuration = original.setting.value
    expect(configuration.client_base_url).toBe(`http://127.0.0.1:${port}`)
    expect((await fetch(`http://127.0.0.1:${port}/api/v1/settings/artifact_settings`)).status).toBe(401)
    try {
      await refreshDesktop()
      await browser.tauri.switchWindow('main')
      await openSettingsGroup('data')
      const address = await $('#artifact-client-base-url')
      await expect(address).toHaveValue(configuration.client_base_url)
      await address.setValue('https://desktop.example:9443/client/prefix')
      // 失焦不提交：只有「保存」才写入。
      const artifacts = await $('#artifacts')
      await artifacts.$('button=Save').click()
      await expect(artifacts.$('button=Save')).not.toExist()
      await refreshDesktop()
      await expect($('#artifact-client-base-url')).toHaveValue('https://desktop.example:9443/client/prefix')
      const persisted = (await readArtifact()).setting.value
      expect(persisted.client_base_url).toBe('https://desktop.example:9443/client/prefix')
    } finally {
      await adminRequest(port, '/settings/artifact_settings', {
        method: 'PUT',
        body: JSON.stringify({ ...original, revision: (await readArtifact()).revision }),
      })
    }
  })
  it('tests credential rules through the actual desktop page while protection is disabled', async () => {
    await browser.execute(() => {
      localStorage.setItem('stravia-locale', 'en-US')
      localStorage.setItem('stravia-sidebar-state', 'expanded')
    })
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    await adminRequest(port, '/settings/reversible_redaction_enabled', {
      method: 'PUT',
      body: JSON.stringify({
        revision: ((await adminRequest(port, '/settings/reversible_redaction_enabled')) as { revision: number })
          .revision,
        setting: { key: 'reversible_redaction_enabled', value: false },
      }),
    })
    const before = await adminRequest(port, '/reversible-redaction/discoveries')
    await refreshDesktop()
    await browser.tauri.switchWindow('main')
    await openAdminTask('reversible-redaction')
    await expect($('//h1[normalize-space()="Credential Protection"]')).toBeDisplayed()
    await expect($('#reversible-redaction-enabled')).toHaveAttribute('aria-checked', 'false')

    const matchingTab = await $('//button[@role="tab" and normalize-space()="Matching test"]')
    await matchingTab.click()
    await expect(matchingTab).toHaveAttribute('aria-selected', 'true')
    const sample = 'ghp_9Er8nQ3wM0tY5bS7uL4oG6xI2kC1dZaVfJpH'
    const input = await $('#credential-test-input')
    await expect(input).toBeDisplayed()
    await input.setValue(`配置😀\n${sample}`)
    await expect(input).toHaveValue(`配置😀\n${sample}`)
    await $('button=Test matching').click()
    const result = await $('[aria-labelledby="test-results-title"] li button')
    await expect(result).toBeDisplayed()
    await expect(result).toHaveText(expect.stringContaining('Line 2, col 1'))
    await result.click()
    expect(
      await browser.execute(() => {
        const input = document.getElementById('credential-test-input') as HTMLTextAreaElement
        return input.value.slice(input.selectionStart, input.selectionEnd)
      }),
    ).toBe(sample)
    expect(await adminRequest(port, '/settings/reversible_redaction_enabled')).toMatchObject({
      setting: { value: false },
    })
    expect(await adminRequest(port, '/reversible-redaction/discoveries')).toEqual(before)
    await $('button=Clear input and results').click()
    await expect($('#credential-test-input')).toHaveValue('')
  })

  it('boots the native shell with the WebDriver bridge', async () => {
    await browser.execute(() => {
      localStorage.setItem('stravia-locale', 'en-US')
      localStorage.setItem('stravia-sidebar-state', 'expanded')
    })
    await refreshDesktop()
    await browser.tauri.switchWindow('main')
    const serverPort = await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))
    const portState = (await browser.tauri.execute(({ core }) =>
      core.invoke('get_desktop_port_state'),
    )) as DesktopPortState
    expect(serverPort).toEqual(expect.any(Number))
    expect(portState.currentPort).toEqual(serverPort)
    const nativeSession = (await browser.tauri.execute(({ core }) =>
      core.invoke('get_admin_session'),
    )) as DesktopAdminSession
    expect(nativeSession).not.toHaveProperty('refresh_token')
    await expectProtectedStatus(portState.currentPort, nativeSession.access_token)
    await refreshDesktop()
    const restoredSession = (await browser.tauri.execute(({ core }) =>
      core.invoke('get_admin_session'),
    )) as DesktopAdminSession
    await expectProtectedStatus(portState.currentPort, restoredSession.access_token)
    expect(
      await browser.execute(
        (accessToken) => Object.values(localStorage).some((value) => value.includes(accessToken)),
        nativeSession.access_token,
      ),
    ).toBe(false)

    await $('nav a[data-sidebar="menu-button"][href="/admin"]').click()

    const navigationTrigger = await $('header button[aria-label="Collapse navigation"]')
    await expect(navigationTrigger).toBeDisplayed()

    if (portState.mode === 'fallback') {
      const notice = await $('[role="status"][aria-labelledby="desktop-port-warning-title"]')
      await expect(notice).toBeDisplayed()
      await expect(notice.$('#desktop-port-warning-title')).toBeDisplayed()
      await expect(notice.$('#desktop-port-warning-title')).toHaveText('Fixed port unavailable')
      await notice.$('a=Resolve in Client Settings').click()
    } else if (portState.mode === 'configError') {
      const notice = await $('[role="alert"][aria-labelledby="desktop-port-error-title"]')
      await expect(notice).toBeDisplayed()
      await expect(notice.$('#desktop-port-error-title')).toBeDisplayed()
      await expect(notice.$('#desktop-port-error-title')).toHaveText('Port settings unavailable')
      await notice.$('a=Open Client Settings').click()
    } else {
      await openSettingsGroup('network')
    }

    await expect($('//h2[normalize-space()="Client"]')).toBeDisplayed()
    await expect($('#desktop-fixed-port')).toHaveValue(String(portState.fixedPort ?? portState.currentPort))
    await expect($('input[type="password"]')).not.toExist()
    await $('button[aria-label="Personal menu"]').click()
    await expect($('//*[@role="menuitem" and normalize-space()="Sign out"]')).not.toExist()
    await $('a[href="/account"]').click()
    await expect($('#device #desktop-launch-at-login')).toBeEnabled()
    await expect($('#experimental-features #experimental-features-enabled')).toBeEnabled()
    await expect($('#device #experimental-features')).not.toExist()
    await expect($('#credentials')).not.toExist()
    await expect($('#desktop-fixed-port')).not.toExist()
    await openSettingsGroup('network')
    await $('#client h2').scrollIntoView()
    await expect($('#client h2')).toBeDisplayedInViewport()
    await expect($('#desktop-fixed-port')).toBeDisplayed()

    let activePort = portState.currentPort
    if (portState.mode !== 'fixed') {
      const nextPort = await unusedPort()
      await $('#desktop-fixed-port').setValue(String(nextPort))
      const previousTimeOrigin = await browser.execute(() => performance.timeOrigin)
      await $('button=Save Port').click()
      await expectPortSwitch(previousTimeOrigin, nextPort)
      activePort = nextPort
      await expectProtectedStatus(nextPort, nativeSession.access_token)
    }

    let replacementPort = await unusedPort()
    if (replacementPort === activePort) replacementPort = await unusedPort()
    await $('#desktop-fixed-port').setValue(String(replacementPort))
    await $('button=Save Port').click()
    const confirmation = await $('[data-slot="alert-dialog-title"]')
    await expect(confirmation).toHaveText('Change the port?')
    await expect($('[role="alertdialog"]')).toHaveText(expect.stringContaining(`127.0.0.1:${activePort}`))
    const previousTimeOrigin = await browser.execute(() => performance.timeOrigin)
    await $('button=Change Port').click()
    await expectPortSwitch(previousTimeOrigin, replacementPort)
    await expectProtectedStatus(replacementPort, nativeSession.access_token)

    expect(await adminRequest(replacementPort, '/updates')).toMatchObject({
      download_supported: true,
      last_failure: null,
      available_update: { version: '9.9.9', download_available: true },
    })
    await openSettingsGroup('general')
    await expect($('button=Download update')).toBeDisplayed()
    await $('button=Download update').click()
    await expect($('[role="progressbar"]')).toHaveAttribute('aria-valuenow', '50')
    await expect($('button=Pause')).not.toExist()
    await expect($('button=Cancel')).not.toExist()
    await expect($('[data-slot="dialog-title"]')).toHaveText('Install Stravia 9.9.9?')
    await expect($('[data-slot="dialog-content"]').$('button=Exit and install')).toBeEnabled()
    await (await $('[data-slot="dialog-content"]')).$('button=Close').click()
    await expect($('[data-slot="dialog-title"]')).not.toExist()
    await $('button=Exit and install').click()
    await expect($('[data-slot="dialog-title"]')).toHaveText('Install Stravia 9.9.9?')
    await (await $('[data-slot="dialog-content"]')).$('button=Exit and install').click()
    await browser.waitUntil(
      async () => {
        const state = (await browser.tauri.execute(({ core }) =>
          core.invoke('get_desktop_update_state'),
        )) as DesktopUpdateState
        return state.phase === 'installing'
      },
      { timeout: 10_000, timeoutMsg: 'desktop updater did not enter the installing state' },
    )
  })

  it('writes Codex global configuration incrementally from the actual Connect page', async () => {
    await browser.execute(() => {
      localStorage.setItem('stravia-locale', 'en-US')
      localStorage.setItem('stravia-sidebar-state', 'expanded')
    })
    const runRoot = process.env.STRAVIA_DESKTOP_E2E_RUN_ROOT
    const codexHome = process.env.CODEX_HOME
    if (!runRoot || !codexHome) throw new Error('Desktop smoke isolation directories were not configured')
    const relativeCodexHome = relative(resolve(runRoot), resolve(codexHome))
    if (
      !relativeCodexHome ||
      isAbsolute(relativeCodexHome) ||
      relativeCodexHome.startsWith('..') ||
      basename(runRoot).startsWith('stravia-desktop-e2e-') === false
    ) {
      throw new Error(`Refusing to run Connect Apply outside the isolated desktop smoke directory: ${codexHome}`)
    }

    await mkdir(codexHome, { recursive: true })
    const configPath = join(codexHome, 'config.toml')
    await writeFile(
      configPath,
      [
        'model = "user-current-model"',
        'approval_policy = "never"',
        '',
        '[model_providers.existing]',
        'name = "Existing provider"',
        'base_url = "https://existing.invalid/v1"',
        '',
        '[model_providers.stravia.http_headers]',
        'X-Stravia-Skip-Injection = "web_search.query"',
        'X-Workspace = "custom"',
        '',
        '[profiles.personal]',
        'model = "profile-current-model"',
        '',
      ].join('\n'),
      'utf8',
    )

    const serverPort = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const fixtureSuffix = basename(runRoot).slice('stravia-desktop-e2e-'.length)
    const modelId = `desktop-smoke-${fixtureSuffix}`
    const keyName = `Desktop smoke key ${fixtureSuffix}`
    let provider: CreatedResource | undefined
    let route: CreatedRoute | undefined
    let project: CreatedResource | undefined
    let apiKey: CreatedResource | undefined
    const failures: unknown[] = []

    try {
      provider = createdResource(
        await adminRequest(serverPort, '/providers', {
          method: 'POST',
          body: JSON.stringify({
            name: `Desktop smoke provider ${fixtureSuffix}`,
            source: {
              type: 'custom',
              vendor: 'custom',
              channel: 'default',
              protocol: 'open-responses',
              base_url: 'https://desktop-smoke.invalid',
            },
            credential: { type: 'none' },
            proxy_mode: 'none',
          }),
        }),
        'Provider',
      )
      await adminRequest(serverPort, `/providers/${provider.id}/models`, {
        method: 'POST',
        body: JSON.stringify({
          model_id: modelId,
          metadata: { id: modelId, name: 'Desktop Smoke Model', modalities: { input: ['text'], output: ['text'] } },
        }),
      })
      route = createdRoute(
        await adminRequest(serverPort, '/models/actions/bind', {
          method: 'POST',
          body: JSON.stringify({ backend_kind: 'provider', provider_id: provider.id, model: modelId }),
        }),
      )
      expect(route.purpose).toBe('inference')
      project = createdResource(
        await adminRequest(serverPort, '/projects', {
          method: 'POST',
          body: JSON.stringify({
            name: `Desktop smoke project ${fixtureSuffix}`,
            allow_all_models: false,
            model_ids: [route.id],
          }),
        }),
        'Project',
      )
      apiKey = createdResource(
        await adminRequest(serverPort, '/api-keys', {
          method: 'POST',
          body: JSON.stringify({ key: `sk-desktop-smoke-${fixtureSuffix}`, name: keyName, project_id: project.id }),
        }),
        'API Key',
      )

      // 管理 API 在页面外准备夹具，重新加载以免复用前一个 smoke 的配置查询缓存。
      await refreshDesktop()
      await browser.tauri.switchWindow('main')
      const projectPath = '/projects/' + encodeURIComponent(project.id)
      await browser.url(new URL(projectPath, await browser.getUrl()).href)
      await $(`nav a[data-sidebar="menu-button"][href="${projectPath}/connect"]`).click()
      await expect(browser).toHaveUrl(expect.stringContaining(projectPath + '/connect'))
      await expect($('//h1[normalize-space()="Connect clients"]')).toBeDisplayed()
      await $('#cli-key').click()
      await browser.keys('ArrowDown')
      await expect($(`//*[@role="option" and contains(normalize-space(), "${keyName}")]`)).toBeDisplayed()
      await browser.keys(keyName)
      await browser.keys('Enter')
      await expect($('#cli-key')).toHaveText(expect.stringContaining(keyName))

      const writeConfiguration = await $('button=Write configuration')
      const copyConfiguration = await $('button=Copy configuration')
      await expect(writeConfiguration).toBeDisplayed()
      await expect(writeConfiguration).toBeEnabled()
      await expect(copyConfiguration).toBeDisplayed()
      await expect(copyConfiguration).toBeEnabled()
      const incrementalPreview = await $('pre.route-code-plane')
      await expect(incrementalPreview).toBeDisplayed()
      await expect(incrementalPreview).toHaveText(expect.stringContaining('model_provider = "stravia"'))
      await expect(incrementalPreview).toHaveText(
        expect.stringContaining('X-Stravia-Skip-Injection = "web_search.query"'),
      )
      await expect(incrementalPreview).not.toHaveText(expect.stringContaining('user-current-model'))
      await expect(incrementalPreview).not.toHaveText(expect.stringContaining('approval_policy'))
      await expect(incrementalPreview).not.toHaveText(expect.stringContaining('X-Workspace'))

      // 最大化和 WebDriver 切窗不保证 Windows 前台焦点；只请求现有文档焦点，并在复制前核验真实前提。
      await browser.maximizeWindow()
      await browser.execute(() => window.focus())
      await browser.waitUntil(() => browser.execute(() => document.hasFocus()), {
        timeout: 10_000,
        timeoutMsg: 'native clipboard requires the desktop WebView to have foreground focus',
      })
      const renderedConfiguration = await browser.execute(() => {
        const preview = document.querySelector('pre.route-code-plane')
        if (!preview?.textContent) throw new Error('Connect configuration preview was empty')
        return preview.textContent
      })
      await copyConfiguration.click()
      await browser.waitUntil(() => nativeClipboardMatches(renderedConfiguration), {
        timeout: 10_000,
        timeoutMsg: 'native clipboard did not contain the rendered configuration',
      })

      await writeConfiguration.click()
      let writtenConfig: unknown
      await browser.waitUntil(
        async () => {
          // WDIO 运行于 Node，复用 Bun TOML parser，避免把完成状态或用户配置保留绑定到序列化文案。
          writtenConfig = JSON.parse(
            execFileSync(
              'bun',
              ['-e', 'process.stdout.write(JSON.stringify(Bun.TOML.parse(await Bun.stdin.text())))'],
              { input: await readFile(configPath, 'utf8'), encoding: 'utf8' },
            ),
          )
          // 已存在的文件不代表写入完成；等增量服务记录出现后再核验原有用户配置。
          if (typeof writtenConfig !== 'object' || writtenConfig === null || !('model_providers' in writtenConfig)) {
            return false
          }
          const providers = writtenConfig.model_providers
          return (
            typeof providers === 'object' &&
            providers !== null &&
            'stravia' in providers &&
            typeof providers.stravia === 'object' &&
            providers.stravia !== null &&
            'model_catalog_url' in providers.stravia
          )
        },
        { timeout: 10_000, timeoutMsg: 'Codex configuration did not receive the Stravia provider' },
      )

      const apiKeyValue = `sk-desktop-smoke-${fixtureSuffix}`
      const catalogUrl = `http://127.0.0.1:${serverPort}/codex/models`
      expect(writtenConfig).toMatchObject({
        model: 'user-current-model',
        approval_policy: 'never',
        model_provider: 'stravia',
        features: { api_key_model_discovery: true },
        model_providers: {
          existing: { name: 'Existing provider', base_url: 'https://existing.invalid/v1' },
          stravia: {
            model_catalog_url: catalogUrl,
            supports_websockets: true,
            experimental_bearer_token: apiKeyValue,
            http_headers: { 'X-Stravia-Skip-Injection': 'web_search.query', 'X-Workspace': 'custom' },
          },
        },
        profiles: { personal: { model: 'profile-current-model' } },
      })
      // 静态 `model_catalog_json` 优先于 `model_catalog_url`，Apply 必须不留下它，实时目录才会生效。
      expect(writtenConfig).not.toHaveProperty('model_catalog_json')

      // 用写入的地址和密钥拉取目录，等同 Codex 的实时发现请求。
      const catalogResponse = await fetch(`${catalogUrl}?client_version=0.0.0`, {
        headers: { Authorization: `Bearer ${apiKeyValue}` },
      })
      expect(catalogResponse.status).toBe(200)
      const catalogPayload: unknown = await catalogResponse.json()
      if (typeof catalogPayload !== 'object' || catalogPayload === null || !('models' in catalogPayload)) {
        throw new Error('Codex model catalog did not contain a models collection')
      }
      if (!Array.isArray(catalogPayload.models)) throw new Error('Codex model catalog models value was not an array')
      const writtenModel = catalogPayload.models.find(
        (candidate) =>
          typeof candidate === 'object' && candidate !== null && 'slug' in candidate && candidate.slug === modelId,
      )
      expect(writtenModel).toBeDefined()

      // A file can change between preview and apply. Never overwrite a broken edit.
      await expect(writeConfiguration).toBeEnabled()
      const invalid = '[model_providers.stravia.http_headers'
      await writeFile(configPath, invalid, 'utf8')
      await writeConfiguration.click()
      await expect($('//*[starts-with(text(), "Could not write configuration:")]')).toBeDisplayed()
      expect(await readFile(configPath, 'utf8')).toBe(invalid)

      // 每个客户端都要在独立的全局目录内安装，安装后的扩展和配置与服务端下载一致。
      const host = `http://127.0.0.1:${serverPort}`
      const options = (await adminRequest(serverPort, '/connect-clients/omp-options', {
        method: 'POST',
        body: JSON.stringify({ apiKey: apiKeyValue }),
      })) as { models: { modelId: string; displayName: string }[] }
      expect(options.models.map((model) => model.modelId)).toEqual([route.model_id])
      const waitForToolReady = async () => {
        await $('[role="alertdialog"]').waitForExist({ reverse: true })
        await $('#cli-tool').waitForEnabled()
      }
      await waitForToolReady()
      for (const [tool, label, home] of [
        ['omp', 'OMP', join(runRoot, '.omp', 'agent')],
        ['pi', 'Pi', join(runRoot, '.pi', 'agent')],
        ['deepseek-harness', 'DeepSeek Harness', join(runRoot, '.dsh')],
        ['opencode', 'OpenCode', join(runRoot, 'xdg-config', 'opencode')],
        ['openclaw', 'OpenClaw', join(runRoot, '.openclaw')],
        ['hermes-agent', 'Hermes Agent', join(runRoot, '.hermes')],
      ]) {
        const settingsPath = join(home, 'stravia.json')
        const trigger = await $('#cli-tool')
        await trigger.click()
        await expect(trigger).toHaveAttribute('aria-expanded', 'true')
        await expect(trigger).toHaveAttribute('aria-controls', expect.stringMatching(/\S/))
        const listId = await trigger.getAttribute('aria-controls')
        const option = await $(`[id="${listId}"] [role="option"][data-value="${tool}"]`)
        await option.waitForDisplayed()
        // 内嵌驱动 2.0.0-next.1 的 click 会发送 Bits UI 2.24.0 支持的 pointerdown/up，直接选值避免键盘高亮竞态。
        await option.click()
        await expect(trigger).toHaveText(label)
        const output = await $('[aria-labelledby="cli-output-title"]')
        await expect(output).toHaveText(expect.stringContaining(settingsPath))
        const previews = await output.$$('pre.route-code-plane')
        expect(previews.length).toBeGreaterThan(0)
        for (const preview of previews) {
          await expect(preview).not.toHaveText(expect.stringContaining(apiKeyValue))
        }
        expect(await output.getProperty('textContent')).not.toContain(apiKeyValue)
        expect(await $('#omp-compaction').isExisting()).toBe(['omp', 'pi', 'deepseek-harness'].includes(tool))
        const portable = (await adminRequest(serverPort, '/connect-clients/preview', {
          method: 'POST',
          body: JSON.stringify({
            tool,
            host,
            apiKey: apiKeyValue,
            models: options.models,
            omp: { webSearch: false, imageGeneration: false },
          }),
        })) as { downloads: { path: string; content: string }[] }
        const settings = portable.downloads.find((file) => file.path.endsWith('/stravia.json'))
        if (!settings) throw new Error('Missing extension settings')
        const prefix = settings.path.slice(0, -'stravia.json'.length)
        const files = portable.downloads.filter((file) => file !== settings)
        expect(files.length).toBeGreaterThan(0)
        const targets = files.map((file) => {
          expect(file.path.startsWith(prefix)).toBe(true)
          return join(home, file.path.slice(prefix.length))
        })
        for (const target of targets) {
          await expect(output).toHaveText(expect.stringContaining(target))
          expect(existsSync(target)).toBe(false)
        }
        await $('button=Write configuration').click()
        await expect($('[role="alertdialog"]')).toHaveText(expect.stringContaining('executable'))
        expect(existsSync(settingsPath)).toBe(false)
        await $('button=Install extension and configuration').click()
        await browser.waitUntil(() => existsSync(settingsPath) && targets.every((target) => existsSync(target)), {
          timeoutMsg: label + ' extension and settings were not installed together',
        })
        await waitForToolReady()
        expect(await readFile(settingsPath, 'utf8')).toBe(settings.content)
        expect(JSON.parse(settings.content)).toMatchObject({
          host,
          apiKey: apiKeyValue,
          webSearch: false,
          imageGeneration: false,
        })
        for (const [index, file] of files.entries()) {
          expect(file.content).not.toContain(apiKeyValue)
          expect(await readFile(targets[index], 'utf8')).toBe(file.content)
        }
      }
    } catch (error) {
      failures.push(error)
    }
    const resources = [
      apiKey && `/api-keys/${apiKey.id}`,
      project && `/projects/${project.id}`,
      route && `/models/${encodeURIComponent(route.model_id)}`,
      provider && `/providers/${provider.id}`,
    ].filter((path): path is string => Boolean(path))
    for (const path of resources) {
      try {
        await adminRequest(serverPort, path, { method: 'DELETE' })
      } catch (error) {
        failures.push(error)
      }
    }
    if (failures.length === 1) throw failures[0]
    if (failures.length > 1) throw new AggregateError(failures, 'Desktop Connect smoke and fixture cleanup failed')
  })

  it('captures a rejected request through native Request Records and clears retained diagnostics', async () => {
    const serverPort = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    await openSettingsGroup('advanced')
    await expect($('#diagnostics')).toBeDisplayed()

    const modelId = `desktop-observation-${Date.now().toString(36)}`
    const rejected = await fetch(`http://127.0.0.1:${serverPort}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: modelId, messages: [{ role: 'user', content: 'local smoke' }] }),
    })
    expect(rejected.status).toBe(401)
    await $('#diagnostics a[href="/admin/logs?tab=client-errors"]').click()
    await expect(browser).toHaveUrl(expect.stringContaining('/admin/logs?tab=client-errors'))
    const request = await $(`//table[@aria-label="Client Errors"]//tbody/tr[.//span[@title="${modelId}"]]`)
    await expect(request).toHaveText(expect.stringContaining(modelId))
    await expect(request).toHaveText(expect.stringContaining('Unauthenticated'))
    await expect(request).toHaveText(expect.stringContaining('HTTP 401'))
    await request.$('button').click()
    const inspector = await observationDetails()
    await expect(inspector).toBeDisplayed()
    await expect(inspector.$('button=Debug records')).not.toExist()
    await expect(inspector.$('button=Debug bundle')).toBeEnabled()
    await expect(inspector).toHaveText(expect.stringContaining('HTTP 401'))
    await expect(inspector.$('button=Open interaction')).not.toExist()

    await openSettingsGroup('data')
    await $('#logs').$('button=Clear history').click()
    const confirm = await $('[role="alertdialog"]')
    await expect(confirm).toHaveText(expect.stringContaining('Usage statistics are not deleted'))
    await confirm.$('button=Clear history').click()
    await expect(confirm).not.toExist()
    await openSettingsGroup('advanced')
    await $('#diagnostics a[href="/admin/logs?tab=client-errors"]').click()
    await expect($('//*[normalize-space()="No client errors"]')).toBeDisplayed()
    await expect($(`span[title="${modelId}"]`)).not.toExist()
  })

  it('persists reversible redaction changes through the native management interface', async () => {
    const serverPort = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    await openAdminTask('reversible-redaction')
    const toggle = () => $('#reversible-redaction-enabled')
    const expectSaved = async (value: string) => {
      await expect(browser).toHaveUrl(expect.stringContaining('/reversible-redaction'))
      await expect(toggle()).toBeDisplayed()
      await expect(toggle()).toHaveAttribute('aria-checked', value)
      await expect(toggle()).toBeEnabled()
      await expect(toggle()).toHaveAttribute('aria-busy', 'false')
      expect(await adminRequest(serverPort, '/settings/reversible_redaction_enabled')).toMatchObject({
        setting: { value: value === 'true' },
      })
    }
    await toggle().waitForEnabled()
    const original = await toggle().getAttribute('aria-checked')
    if (original !== 'true' && original !== 'false') {
      throw new Error(`Expected reversible redaction switch state, received ${original}`)
    }
    const changed = original === 'true' ? 'false' : 'true'
    try {
      await toggle().click()
      await expectSaved(changed)
      await openAdminTask('settings')
      await expect(browser).toHaveUrl(expect.stringContaining('/admin/settings'))
      await expect(toggle()).not.toExist()
      await openAdminTask('reversible-redaction')
      // 客户端路由完成后再刷新，避免刷新仍在离开的设置页。
      await expectSaved(changed)
      await refreshDesktop()
      await expectSaved(changed)
    } finally {
      await openAdminTask('reversible-redaction')
      await toggle().waitForEnabled()
      if ((await toggle().getAttribute('aria-checked')) !== original) {
        await toggle().click()
      }
      await expectSaved(original)
    }
  })

  // 退出会关闭共享的原生会话，必须在所有页面交互验证之后执行。
  it('completes live model sync in the tray and cancels discovery on full application exit', async () => {
    const serverPort = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    const nativeSession = (await browser.tauri.execute(({ core }) =>
      core.invoke('get_admin_session'),
    )) as DesktopAdminSession
    let entered!: () => void
    let release!: () => void
    let disconnected!: () => void
    let discoveryEntered = new Promise<void>((resolve) => (entered = resolve))
    let discoveryRelease = new Promise<void>((resolve) => (release = resolve))
    const discoveryDisconnected = new Promise<void>((resolve) => (disconnected = resolve))
    let discoveries = 0
    const upstream = createProvider((request, response) => {
      if (request.url !== '/models') {
        response.writeHead(404)
        response.end()
        return
      }
      discoveries += 1
      const invocation = discoveries
      if (invocation === 2) response.once('close', disconnected)
      entered()
      void discoveryRelease
        .then(() => {
          if (!response.destroyed) {
            response.writeHead(200, { 'content-type': 'application/json' })
            response.end(JSON.stringify({ data: [{ id: 'tray-live-model' }] }))
          }
        })
        .catch((error: unknown) => {
          response.destroy(new Error('Synthetic discovery response failed', { cause: error }))
        })
    })
    await new Promise<void>((resolve, reject) => {
      upstream.once('error', reject)
      upstream.listen(0, '127.0.0.1', resolve)
    })
    const origin = `http://127.0.0.1:${(upstream.address() as AddressInfo).port}`
    const api = (path: string, method = 'GET', body?: unknown) =>
      adminRequest(serverPort, path, { method, ...(body === undefined ? {} : { body: JSON.stringify(body) }) })
    const deadline = async (event: Promise<void>, label: string) => {
      let timer: ReturnType<typeof setTimeout> | undefined
      try {
        await Promise.race([
          event,
          new Promise<never>((_resolve, reject) => {
            timer = setTimeout(() => reject(new Error(label)), 15_000)
          }),
        ])
      } finally {
        if (timer) clearTimeout(timer)
      }
    }
    try {
      const provider = createdResource(
        await api('/providers', 'POST', {
          name: 'Tray background lifetime',
          source: {
            type: 'custom',
            vendor: 'custom',
            channel: 'default',
            protocol: 'openai-compatible',
            base_url: origin,
            models_source: `${origin}/models`,
          },
          credential: { type: 'none' },
          vendor_options: {},
          proxy_mode: 'none',
        }),
        'Tray provider',
      )
      const path = `/providers/${provider.id}/models`
      await api(`${path}/sync-state`, 'PATCH', { automatic_sync: false })
      const completing = api(`${path}/sync`, 'POST', {})
      await deadline(discoveryEntered, 'live model discovery never entered the local fixture')
      await browser.tauri.execute(({ core }) => core.invoke('plugin:window|close', { label: 'main' }))
      expect(
        await browser.tauri.execute(({ core }) => core.invoke('plugin:window|is_visible', { label: 'main' })),
      ).toBe(false)
      await expectProtectedStatus(serverPort, nativeSession.access_token)
      release()
      const summary = (await completing) as { record_id: string; added: number }
      expect(summary.added).toBe(1)
      expect(summary.record_id).toBeTruthy()
      const history = (await api(`/model-changes/${summary.record_id}`)) as {
        changes: Array<{ model_id: string; types: string[] }>
      }
      expect(history.changes.map((change) => change.model_id)).toEqual(['tray-live-model'])
      expect(history.changes[0].types).toContain('added')
      discoveryEntered = new Promise<void>((resolve) => (entered = resolve))
      discoveryRelease = new Promise<void>((resolve) => (release = resolve))
      const cancellation = fetch(`http://127.0.0.1:${serverPort}/api/v1${path}/sync`, {
        method: 'POST',
        headers: { authorization: `Bearer ${nativeSession.access_token}`, 'content-type': 'application/json' },
        body: '{}',
      }).then(
        async (response) => {
          expect(response.status).toBeGreaterThanOrEqual(400)
          const result = (await response.json()) as {
            code: string
            message: string
            commit_state: string
            retryable: boolean
          }
          expect(result.code).toBeTruthy()
          expect(result.message).toBeTruthy()
          expect(['none', 'unknown', 'committed']).toContain(result.commit_state)
          expect(result.retryable).toBe(false)
          return { completed: false }
        },
        (error: unknown) => {
          if (!(error instanceof TypeError)) throw error
          return { completed: false }
        },
      )
      await deadline(discoveryEntered, 'second discovery never entered the local fixture')
      await browser.tauri.execute(({ core }) => {
        setTimeout(() => void core.invoke('plugin:process|exit', { code: 0 }), 0)
      })
      await deadline(discoveryDisconnected, 'full exit left the discovery upstream socket running')
      expect(await cancellation).toEqual({ completed: false })
      await browser.waitUntil(
        async () => {
          try {
            await fetch(`http://127.0.0.1:${serverPort}/healthz`)
            return false
          } catch {
            return true
          }
        },
        { timeout: 10_000, timeoutMsg: 'application exit did not stop the native HTTP listener' },
      )
      // Native exit ends the embedded driver; update the actual instance, not
      // @wdio/globals' read-only proxy.
      globalThis.browser.sessionId = ''
    } finally {
      release()
      upstream.closeAllConnections()
      await new Promise<void>((resolve, reject) => upstream.close((error) => (error ? reject(error) : resolve())))
    }
  })
})
