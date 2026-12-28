import { createHash, randomBytes } from 'node:crypto'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { readFileSync, statSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { $, browser, expect } from '@wdio/globals'

import { waitForDesktopAdmin } from './desktop-ready.js'

function cliOptions() {
  const desktop = process.env.STRAVIA_DESKTOP_E2E_BINARY
  const cwd = process.env.STRAVIA_DESKTOP_E2E_RUN_ROOT
  if (!desktop || !cwd) throw new Error('Missing isolated desktop binary or profile')
  const binary =
    process.env.STRAVIA_CLI_BINARY ?? join(dirname(desktop), process.platform === 'win32' ? 'stravia.exe' : 'stravia')
  return { binary, cwd }
}

function cli(...args: string[]) {
  const { binary, cwd } = cliOptions()
  const result = spawnSync(binary, args, { cwd, encoding: 'utf8', timeout: 15_000 })
  if (result.error) throw result.error
  return result
}

async function loginFromTerminal(instance: string, approve: boolean) {
  const { binary, cwd } = cliOptions()
  const child = spawn(binary, ['login', '--instance', instance, '--no-browser', '--timeout', '30'], { cwd })
  const closed = once(child, 'close')
  let stdout = ''
  let stderr = ''
  child.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()))
  child.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()))
  try {
    const code = /Code: ([\w-]{8})\r?\n/
    await browser.waitUntil(() => code.test(stderr) || child.exitCode !== null || stderr.includes('/cli/authorize'))
    const hint = code.exec(stderr)?.[1]
    if (!hint) throw new Error('Missing Desktop confirmation code')
    const dialog = $('[role="dialog"]')
    await expect(dialog).toHaveText(expect.stringContaining(hint))
    expect(cli('status').status).toBe(3)
    if (approve) {
      await dialog.$('#cli-project').click()
      await $('[role="option"]=CLI project').click()
    }
    await dialog.$(approve ? 'button=批准' : 'button=取消').click()
    await closed
    expect(child.exitCode).toBe(approve ? 0 : 4)
    if (!approve) {
      expect(stdout).toBe('')
      expect(stderr).toContain('denied')
      expect(cli('status').status).toBe(3)
      return
    }
    const path = join(cwd, '.stravia-cli', 'credentials.json')
    const credentials: unknown = JSON.parse(readFileSync(path, 'utf8'))
    if (!credentials || typeof credentials !== 'object' || !('access_token' in credentials)) {
      throw new Error('Missing saved CLI access token')
    }
    expect((stderr + stdout).includes(String(credentials.access_token))).toBe(false)
    if (process.platform !== 'win32') expect(statSync(path).mode & 0o777).toBe(0o600)
    return JSON.parse(stdout) as unknown
  } finally {
    if (child.exitCode === null) child.kill()
    await closed
  }
}

function requestLogin(instance: string, expiresAt?: number) {
  const verifier = randomBytes(32).toString('base64url')
  const request = {
    client_id: 'stravia-cli',
    response_type: 'code',
    redirect_uri: 'http://127.0.0.1:41381/callback',
    state: randomBytes(32).toString('base64url'),
    code_challenge_method: 'S256',
    code_challenge: createHash('sha256').update(verifier).digest('base64url'),
  }
  const response = fetch(`${instance}/api/v1/cli/desktop/authorize`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ ...request, expires_at: expiresAt }),
    signal: AbortSignal.timeout(15_000),
  })
  return { request, verifier, response }
}

async function promptForLogin(instance: string, expiresAt?: number) {
  const { request, verifier, response } = requestLogin(instance, expiresAt)
  const dialog = $('[role="dialog"]')
  await Promise.race([
    dialog.waitForDisplayed(),
    response.then((result) => {
      throw new Error(`Desktop answered before consent: ${result.status}`)
    }),
  ])
  await expect(dialog).toHaveText(expect.stringContaining(request.code_challenge.slice(0, 8)))
  return { dialog, request, verifier, response }
}

async function callback(response: Promise<Response>) {
  const result = await response
  expect(result.status).toBe(200)
  expect(result.headers.get('set-cookie')).toBeNull()
  const reply: unknown = await result.json()
  if (!reply || typeof reply !== 'object' || !('redirect_uri' in reply) || typeof reply.redirect_uri !== 'string') {
    throw new Error('Missing OAuth redirect URI')
  }
  const redirect = new URL(reply.redirect_uri)
  expect(redirect.origin + redirect.pathname).toBe('http://127.0.0.1:41381/callback')
  return redirect
}

async function approve(instance: string, project: string, chinese = false) {
  const { dialog, request, verifier, response } = await promptForLogin(instance)
  const approveButton = dialog.$(chinese ? 'button=批准' : 'button=Approve')
  await expect(approveButton).toBeDisabled()
  await dialog.$('#cli-project').click()
  await $(`[role="option"]=${project}`).click()
  await expect(dialog.$('#cli-project')).toHaveText(project)
  if (process.env.RESOURCE_SCREENSHOTS) {
    await browser.saveScreenshot(join(process.env.RESOURCE_SCREENSHOTS, `cli-${chinese ? 'zh' : 'en'}.png`))
  }
  await approveButton.click()
  const redirect = await callback(response)
  expect(redirect.searchParams.get('state')).toBe(request.state)
  const code = redirect.searchParams.get('code')
  if (!code) throw new Error('Approval did not deliver a code')
  const issued = await fetch(`${instance}/api/v1/cli/token`, {
    method: 'POST',
    body: new URLSearchParams({
      client_id: request.client_id,
      grant_type: 'authorization_code',
      redirect_uri: request.redirect_uri,
      code_verifier: verifier,
      code,
    }),
  })
  expect(issued.status).toBe(200)
  const token = (await issued.json()) as { access_token: string; refresh_token: string; device_id: string }
  const rotated = await fetch(`${instance}/api/v1/cli/token`, {
    method: 'POST',
    body: new URLSearchParams({
      client_id: request.client_id,
      grant_type: 'refresh_token',
      refresh_token: token.refresh_token,
    }),
  })
  expect(rotated.status).toBe(200)
  const next = (await rotated.json()) as typeof token
  expect(next.device_id).toBe(token.device_id)
  const previous = await fetch(`${instance}/api/v1/cli/me`, {
    headers: { authorization: `Bearer ${token.access_token}` },
  })
  expect(previous.status).toBe(401)
  return { authorization: `Bearer ${next.access_token}` }
}

// 只有显式运行跨宿主门禁时才需要 Python。原生会话只经匿名管道交给隔离夹具，不给 CLI。
function parity(instance: string, phase: 'before' | 'after' | 'restored', native?: string) {
  const python = process.env.STRAVIA_CLI_PARITY_PYTHON
  if (!python) return
  const result = spawnSync(
    python,
    ['-m', 'pytest', '-qs', '--tb=short', `tests/e2e/storage/cli_host_parity.py::test_desktop_${phase}`],
    {
      cwd: fileURLToPath(new URL('../../../', import.meta.url)),
      input: JSON.stringify({ instance, native }),
      stdio: ['pipe', 'inherit', 'inherit'],
      timeout: 120_000,
    },
  )
  if (result.error) throw result.error
  expect(result.status).toBe(0)
}

async function restartAndVerify(instance: string, active: HeadersInit, revoked: HeadersInit, expected: unknown) {
  const binary = process.env.STRAVIA_DESKTOP_E2E_BINARY
  if (!binary || !process.env.STRAVIA_DESKTOP_E2E_RUN_ROOT)
    throw new Error('Missing isolated desktop binary or profile')
  const pid = Number(process.env.STRAVIA_DESKTOP_E2E_PID)
  if (!Number.isSafeInteger(pid) || pid <= 0) throw new Error('Missing embedded Desktop process ID')
  const me = (headers: HeadersInit) => fetch(`${instance}/api/v1/cli/me`, { headers })
  const before = JSON.parse(cli('status').stdout) as unknown
  // 真实退出会同时停止嵌入式驱动；重启后只用原 CLI 凭据和原地址观察结果。
  await browser.tauri.execute(({ core }) => {
    setTimeout(() => void core.invoke('exit_desktop'), 0)
  })
  // HTTP 先停止，此时旧进程可能仍在撤销原生会话并持有单实例锁。
  await browser.waitUntil(
    () => {
      try {
        process.kill(pid, 0)
        return false
      } catch (error) {
        if (error instanceof Error && 'code' in error && error.code === 'ESRCH') return true
        throw error
      }
    },
    { timeoutMsg: 'The original Desktop process did not exit' },
  )
  globalThis.browser.sessionId = ''
  const offline = cli('status')
  expect(offline.status).toBe(1)
  expect(offline.stdout).toBe('')
  expect(offline.stderr).toContain('Cannot reach')
  expect(offline.stderr).toContain('Desktop')
  for (const args of [['--version'], ['--help'], ['login', '--help'], ['project', 'bind', '--help']]) {
    expect(cli(...args).status).toBe(0)
  }
  expect(cli('tools', 'call', '--help').status).toBe(1)
  const env = { ...process.env }
  if (env.STRAVIA_CLI_PARITY_PYTHON) {
    const state = JSON.parse(readFileSync(join(cliOptions().cwd, 'parity-state.json'), 'utf8')) as { model: string }
    env.STRAVIA_CLI_PARITY_MODEL = state.model
  }
  await withRestartedDesktop(binary, env, instance, async () => {
    const restored = await me(active)
    expect(restored.status).toBe(200)
    expect(await restored.json()).toEqual(expected)
    expect((await me(revoked)).status).toBe(401)
    const resumed = cli('status')
    expect(resumed.status).toBe(0)
    expect(JSON.parse(resumed.stdout)).toEqual(before)
    if (env.STRAVIA_CLI_PARITY_PYTHON) parity(instance, 'after')
    else expect(cli('logout').status).toBe(0)
  })
  if (env.STRAVIA_CLI_PARITY_PYTHON) {
    await withRestartedDesktop(binary, env, instance, () => parity(instance, 'restored'))
  }
  expect(cli('status').status).toBe(3)
}

async function withRestartedDesktop(
  binary: string,
  env: NodeJS.ProcessEnv,
  instance: string,
  verify: () => void | Promise<void>,
) {
  const app = spawn(binary, [], { stdio: 'ignore', env })
  const exited = once(app, 'exit')
  try {
    await browser.waitUntil(
      async () => {
        if (app.exitCode !== null) throw new Error(`Desktop exited during restart: ${app.exitCode}`)
        try {
          return (await fetch(`${instance}/readyz`)).ok
        } catch (error) {
          if (error instanceof TypeError) return false
          throw error
        }
      },
      { timeout: 90_000, timeoutMsg: 'Restarted Desktop did not become ready' },
    )
    await verify()
  } finally {
    if (app.exitCode === null) app.kill()
    await exited
  }
}

describe('Desktop CLI approval', () => {
  let instance: string
  before(async () => {
    await waitForDesktopAdmin()
    const port = (await browser.tauri.execute(({ core }) => core.invoke('get_server_port'))) as number
    instance = `http://127.0.0.1:${port}`
    if (process.env.STRAVIA_CLI_PARITY_PYTHON) {
      writeFileSync(join(cliOptions().cwd, 'data/extensions.json'), '[]', { flag: 'wx' })
    }
    await browser.tauri.execute(({ core }, port) => core.invoke('set_desktop_fixed_port', { port }), port)
  })

  it('never grants native credentials or browser consent over loopback', async () => {
    const api = `${instance}/api/v1`
    const anonymous = await fetch(`${api}/auth/state`)
    expect(anonymous.headers.get('set-cookie')).toBeNull()
    expect(await anonymous.json()).toMatchObject({ mode: 'desktop', authenticated: false, username: null })
    expect((await fetch(`${api}/status`)).status).toBe(401)
    expect((await fetch(`${api}/cli/me`)).status).toBe(401)
    const native = (await browser.tauri.execute(({ core }) => core.invoke('get_admin_session'))) as {
      access_token: string
    }
    const headers = { authorization: `Bearer ${native.access_token}`, 'content-type': 'application/json' }
    const post = (path: string, input: object) =>
      fetch(api + path, { method: 'POST', headers, body: JSON.stringify(input) })
    expect((await post('/auth/login', { username: 'admin', password: 'disabled' })).status).toBe(404)
    expect((await post('/auth/refresh', {})).status).toBe(404)
    expect((await fetch(`${api}/cli/me`, { headers })).status).toBe(401)
    const { request, response } = requestLogin(instance, 1)
    expect((await response).status).toBe(410)
    expect((await post('/cli/authorize', { ...request, approved: true, project_id: 'default' })).status).toBe(404)
    expect(
      (await post('/cli/desktop/authorize', { ...request, redirect_uri: 'https://example.invalid/' })).status,
    ).toBe(400)
    const browserRequest = await fetch(`${api}/cli/desktop/authorize`, {
      method: 'POST',
      headers: { ...headers, origin: instance },
      body: JSON.stringify(request),
    })
    expect(browserRequest.status).toBe(403)
  })

  it('dismisses an expired request and does not give it a code', async () => {
    const { dialog, response } = await promptForLogin(instance, Math.floor(Date.now() / 1000) + 5)
    const result = await response
    expect(result.status).toBe(410)
    // Desktop 通过公开扩展路由挂载，非契约错误会按 HTTP 状态归一化。
    expect(await result.json()).toEqual({ code: 'GONE', message: 'Gone', commit_state: 'none', retryable: false })
    await expect(dialog).not.toExist()
    await expect($('body')).toHaveText(expect.stringContaining('This login request ended. Run stravia login again.'))
  })

  it('rejects competing requests and reports cancellation to the original caller', async () => {
    const { dialog, request, response } = await promptForLogin(instance)
    expect((await requestLogin(instance).response).status).toBe(409)
    await dialog.$('button=Cancel').click()
    const redirect = await callback(response)
    expect(Object.fromEntries(redirect.searchParams)).toEqual({ state: request.state, error: 'access_denied' })
    await expect($('body')).toHaveText(expect.stringContaining('Login denied. Run stravia login again'))
  })

  it('delivers the chosen project and native identity only after explicit approval', async () => {
    const native = (await browser.tauri.execute(({ core }) => core.invoke('get_admin_session'))) as {
      access_token: string
    }
    const project = await fetch(`${instance}/api/v1/projects`, {
      method: 'POST',
      headers: { authorization: `Bearer ${native.access_token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ name: 'CLI project' }),
    })
    expect(project.status).toBe(200)
    const { data } = (await project.json()) as { data: { id: string } }
    await browser.url(new URL('/account', await browser.getUrl()).href)
    await expect($('#experimental-features-enabled')).toHaveAttribute('aria-checked', 'false')
    await expect($('#cli-devices')).not.toExist()
    const headers = await approve(instance, 'CLI project')
    await expect($('body')).toHaveText(expect.stringContaining('Login approved. Return to your terminal'))
    await $('#cli-devices').$('button=Refresh').click()
    await expect($('#cli-devices')).toHaveText(expect.stringContaining(data.id))
    const status = await fetch(`${instance}/api/v1/status`, { headers })
    expect(status.status).toBe(200)
    expect(status.headers.get('cache-control')).toBe('no-store')
    expect(await status.json()).toMatchObject({ status: 'running' })
    expect((await fetch(`${instance}/api/v1/cli/devices`, { headers })).status).toBe(401)
    expect((await fetch(`${instance}/api/v1/cli/v2/approvals/pending`, { headers })).status).toBe(401)
    const state = await fetch(`${instance}/api/v1/auth/state`, { headers })
    expect(await state.json()).toMatchObject({ mode: 'desktop', authenticated: false, username: null })
    expect((await fetch(`${instance}/api/v1/exit_desktop`, { method: 'POST', headers })).status).toBe(404)
    expect((await fetch(`${instance}/api/v1/get_admin_session`, { headers })).status).toBe(404)
    expect((await fetch(`${instance}/v1/models`, { headers })).status).toBe(401)
    const me = await fetch(`${instance}/api/v1/cli/me`, { headers })
    expect(me.status).toBe(200)
    const identity: unknown = await me.json()
    expect(identity).toMatchObject({ instance, user: { id: 'instance-admin' }, default_project_id: data.id })

    await browser.execute(() => localStorage.setItem('stravia-locale', 'zh-CN'))
    await browser.refresh()
    await $('nav a[data-sidebar="menu-button"][href="/admin"]').waitForExist()
    const denied = await promptForLogin(instance)
    await denied.dialog.$('button=取消').click()
    expect((await callback(denied.response)).searchParams.get('error')).toBe('access_denied')
    await expect($('body')).toHaveText(expect.stringContaining('已拒绝登录。如需重新申请，请再次运行 stravia login。'))
    const revoked = await approve(instance, 'CLI project', true)
    await expect($('body')).toHaveText(expect.stringContaining('已批准登录。请返回终端完成登录。'))
    expect((await fetch(`${instance}/api/v1/cli/logout`, { method: 'POST', headers: revoked })).status).toBe(204)
    expect((await fetch(`${instance}/api/v1/cli/me`, { headers: revoked })).status).toBe(401)
    const unsupported = cli('login', '--instance', instance, '--device')
    expect(unsupported.status).toBe(1)
    expect(unsupported.stderr).toContain('without --device')
    await browser.url(new URL('/account#experimental-features', await browser.getUrl()).href)
    const experiments = $('#experimental-features-enabled')
    await experiments.click()
    await expect(experiments).toHaveAttribute('aria-checked', 'true')
    await browser.url(new URL(`/projects/${data.id}/connect?tab=stravia-cli`, await browser.getUrl()).href)
    const guide = $('[role="tabpanel"]')
    await expect(guide).toHaveText(expect.stringContaining(`stravia login --instance ${instance}`))
    await expect(guide).toHaveText(expect.stringContaining('stravia tools list --json'))
    await loginFromTerminal(instance, false)
    const login = await loginFromTerminal(instance, true)
    if (!identity || typeof identity !== 'object' || !('user' in identity)) throw new Error('Missing native identity')
    expect(login).toMatchObject({
      instance,
      user: identity.user,
      default_project_id: data.id,
      project: { id: data.id, name: 'CLI project' },
      project_source: 'login',
    })
    expect(JSON.parse(cli('status').stdout)).toEqual(login)
    expect(cli('status', '--text').stdout).toContain('User: instance-admin\n')
    expect(JSON.parse(cli('tools', 'list', '--json').stdout)).toMatchObject({ project_id: data.id })
    expect(JSON.parse(cli('tools', 'describe', 'StraviaRead').stdout)).toMatchObject({ tool: { name: 'StraviaRead' } })
    parity(instance, 'before', native.access_token)
    const current = await fetch(`${instance}/api/v1/cli/me`, { headers })
    expect(current.status).toBe(200)
    await restartAndVerify(instance, headers, revoked, await current.json())
  })
})
