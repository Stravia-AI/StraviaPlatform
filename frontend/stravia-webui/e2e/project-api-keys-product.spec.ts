import { test as base, expect, type APIRequestContext, type BrowserContext } from '@playwright/test'
import { createServer } from 'node:http'
import { createHash, randomBytes } from 'node:crypto'
import { once } from 'node:events'
import { spawn } from 'node:child_process'
import { copyFile, mkdtemp, readFile, rm } from 'node:fs/promises'
import { onboardCli } from './cli-onboarding'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { stripVTControlCharacters } from 'node:util'
import type { ApiKey, Project } from '../src/lib/types'
import { isolateUpdateCheck, productServerEnv } from './prepare-app'

const test = base.extend<{ instance: Instance }>({
  instance: async ({ context, page }, use) => {
    base.setTimeout(120_000)
    const directory = await mkdtemp(join(tmpdir(), 'stravia-project-keys-'))
    const binary =
      process.env.STRAVIA_BINARY ??
      resolve(
        import.meta.dirname,
        '../../../target/test-artifacts/services',
        process.platform === 'win32' ? 'stravia-server.exe' : 'stravia-server',
      )
    const server = spawn(binary, ['--host', '127.0.0.1', '--port', '0', '--data-dir', directory], {
      cwd: directory,
      stdio: ['ignore', 'pipe', 'pipe'],
      env: productServerEnv(),
    })
    const closed = new Promise<void>((resolve) => server.once('close', () => resolve()))
    try {
      const ready = await new Promise<{ origin: string; token: string }>((resolve, reject) => {
        let logs = ''
        const timeout = setTimeout(() => reject(new Error('Isolated production server did not become ready')), 45_000)
        const receive = (chunk: Buffer) => {
          logs += stripVTControlCharacters(chunk.toString())
          const token = /Stravia setup token:\s*(\S+)/.exec(logs)?.[1]
          const port = /(?:Stravia Server listening|startup listener opened)[^\n]*127\.0\.0\.1:(\d+)/.exec(logs)?.[1]
          if (token && port) {
            clearTimeout(timeout)
            resolve({ origin: `http://127.0.0.1:${port}`, token })
          }
        }
        server.stdout?.on('data', receive)
        server.stderr?.on('data', receive)
        server.once('error', (error) => {
          clearTimeout(timeout)
          reject(error)
        })
        server.once('exit', (code) => {
          clearTimeout(timeout)
          reject(new Error(`Server exited before readiness: ${code}`))
        })
      })
      await isolateUpdateCheck(context)
      await context.addInitScript(() => {
        if (!localStorage.getItem('stravia-locale')) localStorage.setItem('stravia-locale', 'en-US')
        localStorage.setItem('stravia-sidebar-state', 'expanded')
      })

      await page.goto(`${ready.origin}/setup`)
      const api = async (path: string, method = 'GET', body?: unknown) => {
        // Setup can navigate the document while completing; the shared cookie
        // context keeps fixture preparation independent of that document lifetime.
        const response = await context.request.fetch(`${ready.origin}/api/v1${path}`, {
          method,
          headers: { 'content-type': 'application/json', 'x-stravia-csrf': '1', origin: ready.origin },
          data: body,
        })
        if (!response.ok()) throw new Error(`${method} ${path}: ${response.status()}`)
        return response.status() === 204 ? undefined : (await response.json()).data
      }
      await api('/setup/claim', 'POST', { token: ready.token })
      await api('/setup/complete', 'POST', {
        database: { backend: 'sqlite' },
        username: 'admin',
        password: 'isolated project password',
        client_base_url: ready.origin,
      })
      await page.goto(`${ready.origin}/login`)
      await page.locator('#admin-username').fill('admin')
      await page.locator('input[autocomplete="current-password"]').fill('isolated project password')
      await page.locator('button[type="submit"]').click()
      await expect(page.locator('#admin-username')).toBeHidden()
      const cli =
        process.env.STRAVIA_CLI_BINARY ??
        join(dirname(binary), process.platform === 'win32' ? 'stravia.exe' : 'stravia')
      await use({ origin: ready.origin, api, cli })
    } finally {
      if (server.exitCode === null) server.kill()
      await closed
      await rm(directory, { recursive: true, force: true })
    }
  },
})

async function issueCli(context: BrowserContext, request: APIRequestContext, origin: string) {
  const redirect_uri = 'http://127.0.0.1:8001/callback'
  const code_verifier = randomBytes(32).toString('base64url')
  const decision = await context.request.post(`${origin}/api/v1/cli/authorize`, {
    headers: { 'x-stravia-csrf': '1', origin },
    data: {
      client_id: 'stravia-cli',
      response_type: 'code',
      redirect_uri,
      state: 'cli-device',
      code_challenge: createHash('sha256').update(code_verifier).digest('base64url'),
      code_challenge_method: 'S256',
      approved: true,
      project_id: 'default',
    },
  })
  expect(decision.status()).toBe(200)
  const code = new URL((await decision.json()).redirect_uri).searchParams.get('code')!
  const issued = await request.post(`${origin}/api/v1/cli/token`, {
    form: { client_id: 'stravia-cli', grant_type: 'authorization_code', redirect_uri, code_verifier, code },
  })
  expect(issued.status()).toBe(200)
  return (await issued.json()) as { access_token: string; refresh_token: string; device_id: string }
}

test('CLI step-up requires an independent decision for each reveal', async ({
  page,
  context,
  request,
  instance: { origin, api },
}) => {
  const key = await api<ApiKey & { key: string }>('/api-keys', 'POST', { name: 'Approval test', project_id: 'default' })
  const grant = await issueCli(context, request, origin)
  const headers = { authorization: `Bearer ${grant.access_token}` }
  const root = `${origin}/api/v1/cli/v2/approvals`
  await page.setViewportSize({ width: 360, height: 720 })
  for (const approved of [false, true]) {
    const response = await request.post(root, {
      headers,
      data: { operation_id: 'api_key_reveal', target_key: key.id, project_id: 'default' },
    })
    expect(response.status()).toBe(200)
    const { id, credential, verification_uri } = await response.json()
    const data = { approved: true }
    expect(
      (await request.post(`${root}/${id}`, { headers: { ...headers, origin, 'x-stravia-csrf': '1' }, data })).status(),
    ).toBe(401)
    for (const invalid of [{ origin }, { origin: 'https://invalid.example', 'x-stravia-csrf': '1' }]) {
      expect((await context.request.post(`${root}/${id}`, { headers: invalid, data })).status()).toBe(403)
    }
    await page.goto(origin + verification_uri)
    await expect(page.getByText('Reveal API key', { exact: true })).toBeVisible()
    await expect(page.getByText(key.id, { exact: true })).toBeVisible()
    await expect(page.getByText('Project: default · No request body')).toBeVisible()
    expect((await page.locator('body').innerText()).includes(key.key)).toBe(false)
    const decide = page.getByRole('button', { name: approved ? 'Approve once' : 'Deny', exact: true })
    await context.clearCookies({ name: 'stravia_access' })
    await decide.click()
    await expect(page.getByText(/Your session was restored/)).toBeVisible()
    expect((await (await request.get(`${root}/${id}/status`, { headers })).json()).status).toBe('pending')
    await expect(page.getByText(key.id, { exact: true })).toBeVisible()
    await decide.click()
    await expect(page.getByText(approved ? /Approved for one use/ : /Request denied/)).toBeVisible()
    const reveal = () =>
      request.post(`${origin}/api/v1/api-keys/${key.id}/reveal?project_id=default`, {
        headers: { ...headers, 'x-stravia-approval': credential },
      })
    const result = await reveal()
    expect(result.status()).toBe(approved ? 200 : 403)
    if (approved) expect((await result.json()).data.key === key.key).toBe(true)
    expect((await reveal()).status()).toBe(403)
  }
})

test('CLI step-up keeps the approval link when sign-in is required', async ({
  page,
  context,
  request,
  instance: { origin, api },
}) => {
  const key = await api<ApiKey>('/api-keys', 'POST', { name: 'Sign-in test', project_id: 'default' })
  const grant = await issueCli(context, request, origin)
  const headers = { authorization: `Bearer ${grant.access_token}` }
  const root = `${origin}/api/v1/cli/v2/approvals`
  const response = await request.post(root, { headers, data: { operation_id: 'api_key_reveal', target_key: key.id } })
  expect(response.status()).toBe(200)
  const { id, verification_uri } = await response.json()
  await page.goto(origin + verification_uri)
  await expect(page.getByText(key.id, { exact: true })).toBeVisible()
  await context.clearCookies({ name: /^stravia_(access|refresh)$/ })
  await page.getByRole('button', { name: 'Approve once', exact: true }).click()
  await page.getByRole('button', { name: 'Sign in to continue' }).click()
  await expect(page.locator('#admin-username')).toBeVisible()
  expect(new URL(page.url()).searchParams.get('cli')).toBe(`?approval=${id}`)
  expect((await (await request.get(`${root}/${id}/status`, { headers })).json()).status).toBe('pending')
})

for (const [locale, method] of [
  ['en-US', 'browser'],
  ['zh-CN', 'device'],
] as const) {
  test(`Connect CLI instructions reach first discovery without a model or API Key (${locale}, ${method})`, async ({
    page,
    instance: { origin, api, cli },
  }) => {
    const project = await api<Project>('/projects', 'POST', { name: 'CLI onboarding' })
    await api(`/projects/${project.id}/features/web-fetch`, 'PUT', { mode: 'override', config: { enabled: true } })
    const home = await mkdtemp(join(tmpdir(), 'stravia-cli-onboarding-'))
    const binary = join(home, process.platform === 'win32' ? 'stravia.exe' : 'stravia')
    try {
      await copyFile(cli, binary)
      await onboardCli(page, origin, project, binary, home, locale, method === 'device')
    } finally {
      await rm(home, { recursive: true, force: true })
    }
  })
}

for (const locale of ['en-US', 'zh-CN']) {
  test(`CLI devices can be distinguished and revoked independently (${locale})`, async ({
    page,
    context,
    instance: { origin },
    request,
  }) => {
    const first = await issueCli(context, request, origin)
    const second = await issueCli(context, request, origin)
    const english = locale === 'en-US'
    await page.setViewportSize({ width: 320, height: 640 })
    await page.goto(`${origin}/account`)
    if (!english) await page.getByRole('radio', { name: '简体中文' }).click()
    const devices = page.getByRole('region', { name: english ? 'CLI devices' : 'CLI 设备' })
    const firstLabel = first.device_id.slice(0, 10)
    const secondLabel = second.device_id.slice(0, 10)
    await expect(devices).toContainText(firstLabel)
    await expect(devices).toContainText(secondLabel)
    const markup = await page.content()
    for (const pair of [first, second]) {
      expect(markup.includes(pair.access_token) || markup.includes(pair.refresh_token)).toBe(false)
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(320)
    await devices.getByRole('button', { name: `${english ? 'Revoke' : '撤销'} ${firstLabel}` }).click()
    const dialog = page.getByRole('alertdialog')
    await expect(dialog).toContainText(firstLabel)
    await dialog.getByRole('button', { name: english ? 'Revoke' : '撤销' }).click()
    await expect(devices).not.toContainText(firstLabel)
    await expect(devices).toContainText(secondLabel)
    for (const pair of [first, second]) {
      const me = await request.get(`${origin}/api/v1/cli/me`, {
        headers: { authorization: `Bearer ${pair.access_token}` },
      })
      expect(me.status()).toBe(pair === first ? 401 : 200)
    }
  })

  test(`CLI device authorization from another browser (${locale})`, async ({
    page,
    instance: { origin, api },
    request,
  }) => {
    const english = locale === 'en-US'
    const project = await api<Project>('/projects', 'POST', { name: 'Headless project' })
    await api('/auth/logout', 'POST')
    const start = await request.post(`${origin}/api/v1/cli/device/code`, { form: { client_id: 'stravia-cli' } })
    expect(start.status()).toBe(200)
    const device = await start.json()
    await page.setViewportSize({ width: 320, height: 640 })
    await page.goto(device.verification_uri)
    await page.locator('#admin-username').fill('admin')
    await page.locator('input[autocomplete="current-password"]').fill('isolated project password')
    await page.locator('button[type="submit"]').click()
    await expect(page.getByRole('heading', { name: 'Authorize Stravia CLI' })).toBeVisible()
    if (!english) {
      await page.getByRole('combobox', { name: 'Language' }).click()
      await page.getByRole('option', { name: '简体中文' }).click()
    }
    const code = page.getByRole('textbox', { name: english ? 'Device code' : '设备短码' })
    const next = page.getByRole('button', { name: english ? 'Continue' : '继续', exact: true })
    await code.fill('WRONG-00000')
    await next.click()
    await expect(page.getByText(english ? /Invalid or expired code/ : /短码错误或已过期/)).toBeVisible()
    await code.fill(device.user_code)
    await next.click()
    await expect(page.getByText(device.user_code, { exact: true })).toBeVisible()
    await expect(page.getByText(origin, { exact: true })).toBeVisible()
    await expect(page.getByText(english ? 'Signed in as admin' : '当前登录用户：admin')).toBeVisible()
    const confirm = page.getByRole('button', { name: english ? 'Approve' : '批准', exact: true })
    await expect(confirm).toBeDisabled()
    if (english) {
      await page.getByRole('combobox', { name: 'Default project for this login' }).click()
      await page.getByRole('option', { name: 'Headless project' }).click()
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(320)
    await (english ? confirm : page.getByRole('button', { name: '拒绝', exact: true })).click()
    await expect(page.getByText(english ? /Device approved/ : /已拒绝设备登录/)).toBeVisible()
    await page.close()
    const issued = await request.post(`${origin}/api/v1/cli/device/token`, {
      form: {
        client_id: 'stravia-cli',
        grant_type: 'urn:ietf:params:oauth:grant-type:device_code',
        device_code: device.device_code,
      },
    })
    if (!english) {
      expect(await issued.json()).toEqual({ error: 'access_denied' })
      return
    }
    expect(issued.status()).toBe(200)
    const headers = { authorization: `Bearer ${(await issued.json()).access_token}` }
    const me = `${origin}/api/v1/cli/me`
    const identity = await request.get(me, { headers })
    expect(await identity.json()).toMatchObject({
      instance: origin,
      user: { id: 'instance-admin', username: 'admin' },
      default_project_id: project.id,
    })
    expect((await request.post(`${origin}/api/v1/cli/logout`, { headers })).status()).toBe(204)
    expect((await request.get(me, { headers })).status()).toBe(401)
  })

  test(`CLI authorization after real login selects a project without sharing browser cookies (${locale})`, async ({
    page,
    instance: { origin, api },
    request,
  }) => {
    const project = await api<Project>('/projects', 'POST', { name: 'CLI project' })
    await api('/auth/logout', 'POST')
    await page.setViewportSize({ width: 320, height: 640 })
    const listener = createServer((req, res) => {
      if (!req.url?.startsWith('/callback?')) return res.writeHead(404).end()
      res.end('Returned to CLI')
      listener.emit('callback', new URLSearchParams(req.url.split('?')[1]), Boolean(req.headers.cookie))
    })
    listener.listen(0, '127.0.0.1')
    await once(listener, 'listening')
    try {
      const address = listener.address()
      if (!address || typeof address === 'string') throw new Error('Missing callback listener')
      const redirect_uri = `http://127.0.0.1:${address.port}/callback`
      const code_verifier = randomBytes(32).toString('base64url')
      const params = new URLSearchParams({
        client_id: 'stravia-cli',
        response_type: 'code',
        redirect_uri,
        state: 'test-cli-state',
        code_challenge: createHash('sha256').update(code_verifier).digest('base64url'),
        code_challenge_method: 'S256',
      })
      await page.goto(`${origin}/cli/authorize?${params}`)
      await page.locator('#admin-username').fill('admin')
      await page.locator('input[autocomplete="current-password"]').fill('isolated project password')
      await page.locator('button[type="submit"]').click()
      const english = locale === 'en-US'
      await expect(page.getByRole('heading', { name: 'Authorize Stravia CLI' })).toBeVisible()
      if (!english) {
        await page.getByRole('combobox', { name: 'Language' }).click()
        await page.getByRole('option', { name: '简体中文' }).click()
      }
      await expect(
        page.getByRole('heading', { name: english ? 'Authorize Stravia CLI' : '授权 Stravia CLI' }),
      ).toBeVisible()
      await expect(page.getByText(origin, { exact: true })).toBeVisible()
      const selector = page.getByRole('combobox', {
        name: english ? 'Default project for this login' : '本次登录的默认项目',
      })
      await selector.click()
      await page.getByRole('option', { name: 'CLI project' }).click()
      await expect(selector).toContainText('CLI project')
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(320)
      const callback = once(listener, 'callback')
      await page.getByRole('button', { name: english ? 'Approve' : '取消', exact: true }).click()
      const [query, cookies] = await callback
      expect(cookies).toBe(false)
      expect(query.get('state')).toBe('test-cli-state')
      if (!english) {
        expect(query.get('error')).toBe('access_denied')
        expect(query.has('code')).toBe(false)
        return
      }
      await page.close()
      const issued = await request.post(`${origin}/api/v1/cli/token`, {
        form: {
          client_id: 'stravia-cli',
          grant_type: 'authorization_code',
          redirect_uri,
          code_verifier,
          code: query.get('code'),
        },
      })
      expect(issued.status()).toBe(200)
      const identity = await request.get(`${origin}/api/v1/cli/me`, {
        headers: { authorization: `Bearer ${(await issued.json()).access_token}` },
      })
      expect((await identity.json()).default_project_id).toBe(project.id)
    } finally {
      listener.closeAllConnections()
      listener.close()
    }
  })
}

test('Connect downloads the selected client extension and a private configuration from the real server', async ({
  page,
  instance: { origin, api },
}) => {
  const service = await api<{ id: string }>('/providers', 'POST', {
    name: 'Local provider',
    source: {
      type: 'custom',
      vendor: 'custom',
      channel: 'default',
      protocol: 'open-responses',
      base_url: 'http://127.0.0.1:9',
    },
    credential: { type: 'none' },
    vendor_options: {},
  })
  await api('/providers/' + service.id + '/models', 'POST', {
    model_id: 'chat',
    metadata: { name: 'Chat', modalities: { input: ['text'], output: ['text'] } },
  })
  await api('/models/actions/bind', 'POST', { backend_kind: 'provider', provider_id: service.id, model: 'chat' })
  const key = await api<ApiKey & { key: string }>('/api-keys', 'POST', { name: 'Local client', project_id: 'default' })
  await page.goto(origin + '/projects/default/connect')
  for (const [label, path] of [
    ['Pi', '~/.pi/agent/'],
    ['DeepSeek Harness', '~/.dsh/'],
    ['OpenCode', '~/.config/opencode/'],
    ['OpenClaw', '~/.openclaw/'],
    ['Hermes Agent', '~/.hermes/'],
  ]) {
    await page.locator('#cli-tool').click()
    await page.getByRole('option', { name: label, exact: true }).click()
    await expect(page.getByText(path + 'stravia.json', { exact: true })).toBeVisible()
    await expect(page.getByRole('switch', { name: 'Stravia image generation' })).toBeDisabled()
    await expect(page.getByRole('switch', { name: 'Stravia web search' })).toBeDisabled()
    const preview = page.locator('pre.route-code-plane').first()
    await expect(preview).not.toContainText(key.key)
    await expect(preview).not.toContainText('compactionModel')
    const supportsCompaction = label === 'Pi' || label === 'DeepSeek Harness'
    const compaction = page.getByLabel('Preferred compaction model', { exact: true })
    if (supportsCompaction) {
      await compaction.click()
      await page.getByRole('option', { name: /Chat/i }).click()
      await expect(preview).toContainText('compactionModel')
    } else {
      await expect(compaction).toHaveCount(0)
    }
    await page
      .getByText(/View extension source/)
      .first()
      .click()
    await expect(page.locator('pre.route-code-plane').nth(1)).toBeVisible()
    const pending = page.waitForEvent('download')
    await page.getByRole('button', { name: 'Download stravia.json', exact: true }).click()
    const download = await pending
    expect(download.suggestedFilename()).toBe('stravia.json')
    const settings = JSON.parse(await readFile(await download.path(), 'utf8'))
    expect(settings).toMatchObject({ host: origin, apiKey: key.key, webSearch: false, imageGeneration: false })
    if (supportsCompaction) expect(settings.compactionModel).toBe('chat')
    else expect(settings).not.toHaveProperty('compactionModel')
  }
})

test('project keys stay in their workspace; editing and failed saves preserve permissions and drafts', async ({
  page,
  instance: ready,
}) => {
  const { api } = ready
  const team: Project = await api('/projects', 'POST', { name: 'Engineering' })
  const project = ready.origin + '/projects/' + team.id
  await page.goto(project + '/connect')
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'OpenCode', exact: true }).click()
  await page.getByRole('button', { name: 'Create an API Key', exact: true }).click()
  await expect(page).toHaveURL(project + '/api-keys')
  const editor = page.getByRole('dialog')
  await expect(editor.getByRole('combobox', { name: 'Project' })).toHaveCount(0)
  const name = editor.getByLabel('Name', { exact: true })
  await name.fill('Shared client')
  const shared = editor.getByRole('switch', { name: 'Project shared key' })
  await expect(shared).not.toBeChecked()
  await shared.click()
  const recall = editor.getByRole('switch', { name: 'History recall' })
  await recall.click()
  const save = editor.getByRole('button', { name: 'Save API Key' })
  await save.click()
  await editor.getByRole('button', { name: 'Done' }).click()
  expect(await api('/api-keys?project_id=default')).toEqual({ items: [], total: 0 })
  const {
    items: [created],
  }: { items: ApiKey[] } = await api('/api-keys?project_id=' + team.id)
  expect(created).toMatchObject({
    name: 'Shared client',
    project_id: team.id,
    ownership: 'shared',
    owner_user_id: null,
    history_recall_enabled: true,
  })
  await page.getByRole('link', { name: 'Continue setup', exact: true }).click()
  await expect(page).toHaveURL(project + '/connect')
  await expect(page.locator('#cli-tool')).toContainText('OpenCode')
  await expect(page.getByRole('button', { name: 'Write configuration' })).toHaveCount(0)
  await api('/api-keys', 'POST', { name: 'Shared client' })
  await api('/api-keys', 'POST', { name: 'Reserved', project_id: team.id })
  await page.goto(project + '/api-keys')
  await expect(page.getByRole('row').filter({ hasText: 'Shared client' })).toContainText('Project shared key')
  await expect(page.getByRole('row').filter({ hasText: 'Reserved' })).toContainText('Personal key')
  await page.getByRole('button', { name: 'Shared client', exact: true }).click()
  await expect(shared).toHaveCount(0)
  await expect(editor.getByText('Project shared key', { exact: true })).toBeVisible()
  await expect(recall).toBeChecked()
  await name.fill('Reserved')
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(name).toHaveValue('Reserved')
  await save.click()
  await expect(page.getByText('An API Key named Reserved already exists.')).toBeVisible()
  await expect(name).toHaveValue('Reserved')
  await name.fill('Updated')
  await save.click()
  await page.getByRole('button', { name: 'Updated', exact: true }).click()
  await expect(name).toHaveValue('Updated')
  await expect(recall).toBeChecked()
  expect(await api('/api-keys/' + created.id + '?project_id=' + team.id)).toMatchObject({
    name: 'Updated',
    history_recall_enabled: true,
  })
  await page.goto(ready.origin + '/projects/default/api-keys')
  await expect(page.getByRole('button', { name: 'Shared client', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Updated', exact: true })).toHaveCount(0)
  await page.evaluate(() => localStorage.setItem('stravia-locale', 'zh-CN'))
  await page.reload()
  await expect(page.getByRole('row').filter({ hasText: 'Shared client' })).toContainText('个人密钥')
  await page.getByRole('button', { name: 'Shared client', exact: true }).click()
  await expect(editor.getByText('个人密钥', { exact: true })).toBeVisible()
})

type Instance = {
  origin: string
  cli: string
  api: <T = unknown>(path: string, method?: string, body?: unknown) => Promise<T>
}

async function withBilledProjects(api: Instance['api'], run: (source: Project, target: Project) => Promise<void>) {
  const provider = createServer((request, response) => {
    request.resume()
    response.writeHead(200, { 'content-type': 'application/json' })
    response.end(
      JSON.stringify(
        request.method === 'GET'
          ? { object: 'list', data: [{ id: 'synthetic', object: 'model', created: 1, owned_by: 'synthetic' }] }
          : {
              id: 'synthetic-completion',
              object: 'chat.completion',
              created: 1,
              model: 'synthetic',
              choices: [{ index: 0, message: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' }],
              usage: { prompt_tokens: 10, completion_tokens: 1, total_tokens: 11 },
            },
      ),
    )
  })
  provider.listen(0, '127.0.0.1')
  await once(provider, 'listening')
  try {
    const address = provider.address()
    if (!address || typeof address === 'string') throw new Error('Local provider has no TCP address')
    const service = await api<{ id: string }>('/providers', 'POST', {
      name: 'Local provider',
      source: {
        type: 'custom',
        vendor: 'custom',
        channel: 'default',
        protocol: 'openai-compatible',
        base_url: 'http://127.0.0.1:' + address.port,
      },
      credential: { type: 'api_key', value: 'synthetic-only' },
      vendor_options: {},
    })
    await api('/providers/' + service.id + '/models', 'POST', {
      model_id: 'synthetic',
      metadata: { name: 'Local model', modalities: { input: ['text'], output: ['text'] } },
    })
    const model = (id: string, amount: string) =>
      api<{ id: string }>('/models', 'POST', {
        model_id: id,
        purpose: 'inference',
        display_name: id,
        targets: [{ backend_kind: 'provider', provider_id: service.id, model: 'synthetic' }],
        billing: { mode: 'per_call', amount, currency: 'usd' },
      })
    const before = await model('before-move', '0.25')
    const after = await model('after-move', '0.50')
    const source: Project = await api('/projects', 'POST', {
      name: 'Source',
      rpm_limit: 20,
      spend_limit: '10',
      allow_all_models: false,
      model_ids: [before.id],
    })
    const target: Project = await api('/projects', 'POST', {
      name: 'Destination',
      allow_all_models: false,
      model_ids: [after.id],
    })
    await run(source, target)
  } finally {
    provider.closeAllConnections()
    provider.close()
  }
}

test('global key moves preserve historical requests and spend and change admission for subsequent calls', async ({
  page,
  context,
  instance: { origin, api },
}) => {
  await withBilledProjects(api, async (source, target) => {
    await api(`/projects/${source.id}/features/web-search`, 'PUT', {
      mode: 'override',
      config: { enabled: false, backend: null },
    })
    await api('/api-keys', 'POST', { name: 'Reserved', project_id: target.id })
    await page.goto(origin + '/admin/api-keys')
    await page.getByRole('button', { name: 'Create API Key' }).click()
    const editor = page.getByRole('dialog')
    const owner = editor.locator('#api-key-project')
    const name = editor.getByLabel('Name', { exact: true })
    const recall = editor.getByRole('switch', { name: 'History recall' })
    const save = editor.getByRole('button', { name: 'Save API Key' })
    await owner.click()
    await page.getByRole('option', { name: 'Source' }).click()
    await name.fill('Mobile')
    await recall.click()
    await save.click()
    await editor.getByRole('button', { name: 'Done' }).click()
    const {
      items: [created],
    }: { items: ApiKey[] } = await api('/api-keys?project_id=' + source.id)
    const keyIn = (id: string) => api('/api-keys/' + created.id + '?project_id=' + id)
    const ask = async (model: string) =>
      (
        await context.request.post(origin + '/v1/chat/completions', {
          headers: {
            Authorization: 'Bearer ' + (await api<{ key: string }>('/api-keys/' + created.id + '/reveal', 'POST')).key,
          },
          data: { model, messages: [{ role: 'user', content: model }] },
        })
      ).status()
    const spend = async (project: Project) => Number((await api<Project>('/projects/' + project.id)).spend?.spent)
    const history = async (project: Project) => {
      type Root = { interactions: { id: string; status: string }[] }
      const forest = await api<{ roots: Root[] }>(
        '/observations/interactions?project_id=' +
          project.id +
          '&start_at=' +
          (Date.now() - 60000) +
          '&end_at=' +
          (Date.now() + 60000),
      )
      return forest.roots.flatMap((root) =>
        root.interactions.filter((item) => item.status === 'completed').map((item) => item.id),
      )
    }
    expect(await ask('before-move')).toBe(200)
    await expect.poll(() => spend(source)).toBe(0.25)
    await expect.poll(() => history(source)).toHaveLength(1)
    const original = await history(source)
    await test.step('old project tabs and filtered key bookmarks retain allocations, access and billed history', async () => {
      const path = '/projects/' + source.id
      await page.goto(origin + path + '?view=features')
      await expect(page.getByRole('link', { name: /Web search/ })).toContainText('Disabled')
      await page.goto(origin + path + '?view=api-keys')
      await expect(page.getByRole('button', { name: 'Mobile', exact: true })).toBeVisible()
      await page.goto(origin + '/api-keys?project_id=' + source.id)
      await expect(page).toHaveURL(origin + '/admin/api-keys?project_id=' + source.id)
      await expect(page.getByRole('button', { name: 'Mobile', exact: true })).toBeVisible()
      await expect(page.getByRole('button', { name: 'Reserved', exact: true })).toHaveCount(0)
      const retained = await api<Project>(path)
      expect(retained).toMatchObject({
        id: source.id,
        rpm_limit: 20,
        allow_all_models: false,
        model_ids: source.model_ids,
      })
      expect(Number(retained.spend_limit)).toBe(10)
      expect(Number(retained.spend?.spent)).toBe(0.25)
      expect(await api(path + '/capabilities')).toMatchObject({
        web_search: { mode: 'override', effective: { enabled: false } },
      })
      expect(await keyIn(source.id)).toMatchObject({ id: created.id, history_recall_enabled: true })
      expect(await history(source)).toEqual(original)
      await page.goto(origin + '/admin/api-keys')
    })
    await page.getByRole('button', { name: 'Mobile', exact: true }).click()
    await name.fill('Reserved')
    await save.click()
    await expect(editor).toBeHidden()
    expect(await keyIn(source.id)).toMatchObject({ name: 'Reserved', history_recall_enabled: true })
    await page
      .getByRole('row')
      .filter({ hasText: 'Source' })
      .getByRole('button', { name: 'Reserved', exact: true })
      .click()
    await owner.click()
    await page.getByRole('option', { name: 'Destination' }).click()
    await save.click()
    const move = page.getByRole('alertdialog', { name: 'Move API Key?' })
    const confirm = move.getByRole('button', { name: 'Move API Key' })
    await confirm.click()
    await expect(move.getByRole('alert')).toContainText('An API Key named Reserved already exists.')
    await expect(confirm).toBeEnabled()
    expect(await keyIn(source.id)).toMatchObject({ history_recall_enabled: true })
    await move.getByRole('button', { name: 'Cancel' }).click()
    await expect(name).toHaveValue('Reserved')
    await expect(owner).toHaveText('Destination')
    await name.fill('Moved')
    await save.click()
    await confirm.click()
    await expect(editor).toBeHidden()
    await page.reload()
    await page.getByRole('button', { name: 'Moved', exact: true }).click()
    await expect(owner).toHaveText('Destination')
    await expect(recall).not.toBeChecked()
    expect(await api('/api-keys?project_id=' + source.id)).toEqual({ items: [], total: 0 })
    expect(await keyIn(target.id)).toMatchObject({ history_recall_enabled: false, name: 'Moved' })
    expect(await ask('before-move')).toBe(403)
    expect(await ask('after-move')).toBe(200)
    await expect.poll(() => spend(target)).toBe(0.5)
    expect(await spend(source)).toBe(0.25)
    await expect.poll(() => history(target)).toHaveLength(1)
    expect(await history(target)).not.toEqual(original)
    expect(await history(source)).toEqual(original)
  })
})

test('user spend is shared across projects but not with a shared key', async ({
  page,
  context,
  instance: { origin, api },
}) => {
  await withBilledProjects(api, async (source, target) => {
    const ask = async (key: ApiKey & { key: string }, model: string) =>
      (
        await context.request.post(origin + '/v1/chat/completions', {
          headers: { Authorization: 'Bearer ' + key.key },
          data: { model, messages: [{ role: 'user', content: model }] },
        })
      ).status()
    const first = await api<ApiKey & { key: string }>('/api-keys', 'POST', { name: 'First', project_id: source.id })
    const second = await api<ApiKey & { key: string }>('/api-keys', 'POST', { name: 'Second', project_id: target.id })
    const spend = async (project: Project) => Number((await api<Project>('/projects/' + project.id)).spend?.spent)
    expect(await ask(first, 'before-move')).toBe(200)
    expect(await ask(second, 'after-move')).toBe(200)
    await expect.poll(() => spend(source)).toBe(0.25)
    await expect.poll(() => spend(target)).toBe(0.5)
    const quota = '/user-quota/spend'
    const limit = await api(quota, 'PUT', {
      spend_limit: '0.75',
      spend_reset_policy: {
        type: 'monthly',
        day: new Date().getUTCDate() < 15 ? 20 : 5,
        time: '00:00',
        timezone: 'UTC',
      },
    })
    expect(limit).toMatchObject({ spend: { spent: '0.75' }, spend_available: '0' })
    expect(await ask(second, 'after-move')).toBe(429)
    const shared = await api<ApiKey & { key: string }>('/api-keys', 'POST', {
      name: 'Pool',
      ownership: 'shared',
      project_id: target.id,
    })
    expect(await ask(shared, 'after-move')).toBe(200)
    await expect.poll(() => spend(target)).toBe(1)
    await page.goto(origin + '/admin/stats')
    await expect(page.getByRole('row').filter({ hasText: 'Personal key' }).filter({ hasText: 'First' })).toContainText(
      '$0.25',
    )
    await expect(page.getByRole('row').filter({ hasText: 'Personal key' }).filter({ hasText: 'Second' })).toContainText(
      '$0.50',
    )
    await expect(page.getByRole('row').filter({ hasText: 'Project shared key' })).toContainText('$0.50')
    await page.setViewportSize({ width: 390, height: 844 })
    await page.evaluate(() => localStorage.setItem('stravia-locale', 'zh-CN'))
    await page.goto(origin + '/settings?view=general')
    await expect(page.getByText(/下次重置:/)).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390)
    const limits = page.getByRole('region', { name: '已有个人限制' })
    await expect(limits).toContainText('$0.75')
    await expect(limits.getByRole('button')).toHaveCount(1)
    await limits.getByRole('button', { name: '解除个人消费上限' }).click()
    const dialog = page.getByRole('alertdialog')
    await expect(dialog).toContainText('已消费金额不会清零')
    await dialog.getByRole('button', { name: '解除限制' }).click()
    await expect(limits).toHaveCount(0)
    expect(await api(quota)).toMatchObject({
      spend_limit: null,
      spend_reset_policy: null,
      spend: { spent: '0.75', next_reset_at: null },
    })
    expect(await spend(target)).toBe(1)
    expect(await ask(second, 'after-move')).toBe(200)
  })
})
