import { expect, test as base, type Page } from '@playwright/test'
import { SQL } from 'bun'
import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { createServer, request, type Server } from 'node:http'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { stripVTControlCharacters } from 'node:util'
import { isolateUpdateCheck, productServerEnv } from './prepare-app'

const binary = resolve(
  process.env.STRAVIA_BINARY ??
    join(
      import.meta.dirname,
      '../../../target/test-artifacts/services',
      process.platform === 'win32' ? 'stravia-server.exe' : 'stravia-server',
    ),
)

export async function api<T>(page: Page, path: string, method = 'GET', body?: unknown): Promise<T> {
  const result = await page.evaluate(
    async ({ path, method, body }) => {
      const response = await fetch(`/api/v1${path}`, {
        method,
        headers: { 'content-type': 'application/json', 'x-stravia-csrf': '1' },
        body: body === undefined ? undefined : JSON.stringify(body),
      })
      const text = await response.text()
      return { status: response.status, text }
    },
    { path, method, body },
  )
  expect(result.status, `${method} ${path}`).toBeGreaterThanOrEqual(200)
  expect(result.status, `${method} ${path}`).toBeLessThan(300)
  return result.text ? (JSON.parse(result.text).data as T) : (undefined as T)
}

export async function stopProxy(server: Server): Promise<void> {
  if (!server.listening) return
  const closed = new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())))
  server.closeAllConnections()
  await closed
}

type ServerOptions = { proxy?: { url: string; origins: string[] }; catalog?: string }

function postgresUrl(): URL {
  let value: unknown = process.env.STRAVIA_TEST_POSTGRES_URL
  if (!value) {
    const mapping = process.env.STRAVIA_STORAGE_TEST_POSTGRES_URLS
    try {
      value =
        mapping === undefined ? process.env.DB_URL : JSON.parse(mapping)?.[process.env.PYTEST_XDIST_WORKER ?? 'master']
    } catch {
      throw new Error('STRAVIA_STORAGE_TEST_POSTGRES_URLS must be a JSON object')
    }
  }
  if (typeof value !== 'string' || !URL.canParse(value))
    throw new Error('Set STRAVIA_TEST_POSTGRES_URL to an isolated PostgreSQL 18 with CREATEDB')
  const url = new URL(value)
  if (!url.hostname && url.searchParams.get('host')?.startsWith('/')) url.hostname = 'localhost'
  if (
    !['postgres:', 'postgresql:'].includes(url.protocol) ||
    !url.hostname ||
    url.searchParams.has('dbname') ||
    url.searchParams.has('database')
  )
    throw new Error('Expected a PostgreSQL test URL with an explicit host and database in the path')
  return url
}

async function launch(directory: string, { proxy, catalog }: ServerOptions, databaseUrl: string) {
  const args = ['--host', '127.0.0.1', '--port', '0', '--log-level', 'info', '--data-dir', directory]
  const env = productServerEnv()
  if (proxy) {
    args.push('--trusted-proxy', '127.0.0.1')
    for (const origin of proxy.origins) args.push('--admin-origin', origin)
    for (const key of ['HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY']) env[key] = env[key.toLowerCase()] = proxy.url
    env.NO_PROXY = env.no_proxy = '127.0.0.1,localhost,::1'
  }
  if (catalog) args.push('--test-catalog-base-url', catalog)
  const server = spawn(binary, args, { cwd: directory, stdio: ['ignore', 'pipe', 'pipe'], env })
  const closed = new Promise<void>((done) => server.once('close', () => done()))
  const stop = async () => {
    if (server.pid && server.exitCode === null && server.signalCode === null && !server.kill())
      throw new Error(`Failed to stop server ${server.pid}`)
    await closed
  }
  try {
    const { port, token } = await new Promise<{ port: number; token: string }>((done, reject) => {
      let text = ''
      const deadline = setTimeout(() => reject(new Error('Server readiness timed out')), 45_000)
      const receive = (chunk: Buffer) => {
        text += stripVTControlCharacters(chunk.toString())
        const token = /Stravia setup token:\s*(\S+)\s/.exec(text)?.[1]
        const port = /Stravia Server listening[^\n]*127\.0\.0\.1:(\d+)(?=\s)/.exec(text)?.[1]
        if (token && port) {
          clearTimeout(deadline)
          server.stdout.off('data', receive)
          server.stderr.off('data', receive)
          server.stdout.resume()
          server.stderr.resume()
          text = ''
          done({ port: Number(port), token })
        }
      }
      server.stdout.on('data', receive)
      server.stderr.on('data', receive)
      server.once('error', (error) => {
        clearTimeout(deadline)
        reject(error)
      })
      server.once('close', (code) => {
        clearTimeout(deadline)
        reject(new Error(`Server exited before readiness (${code})`))
      })
    })
    const setup = async (clientOrigin: string, origin = clientOrigin) => {
      // Playwright 会把请求体写入 trace。仅在测试进程内直连本地服务，复现受信代理的来源头。
      const headers = new Headers({ 'content-type': 'application/json', 'x-stravia-csrf': '1', origin })
      if (proxy) {
        const entry = new URL(origin)
        headers.set('x-forwarded-host', entry.host)
        headers.set('x-forwarded-proto', entry.protocol.slice(0, -1))
      }
      const post = async (path: string, body: unknown, status: number) => {
        const response = await fetch(`http://127.0.0.1:${port}/api/v1${path}`, {
          method: 'POST',
          headers,
          body: JSON.stringify(body),
          redirect: 'error',
          proxy: false,
        }).catch(() => {
          throw new Error(`POST ${path} failed`)
        })
        await response.body?.cancel()
        if (response.status !== status) throw new Error(`POST ${path}: ${response.status}`)
        return response.headers
      }
      const password = randomUUID()
      const claim = await post('/setup/claim', { token }, 204)
      const session = claim.getSetCookie().find((value) => value.startsWith('stravia_setup='))
      if (!session) throw new Error('Missing setup session')
      headers.set('cookie', session.split(';', 1)[0])
      await post(
        '/setup/complete',
        {
          database: { backend: 'postgres', url: databaseUrl },
          username: 'admin',
          password,
          client_base_url: clientOrigin,
        },
        200,
      )
      return async (page: Page) => {
        await page.locator('#admin-username').fill('admin')
        await page.locator('input[autocomplete="current-password"]').fill(password)
        await page.locator('button[type="submit"]').click()
      }
    }
    return { port, setup, stop }
  } catch (error) {
    await stop()
    throw error
  }
}

type Backend = Awaited<ReturnType<typeof launch>>
export type Instance = {
  origin: string
  cli: string
  login: (page: Page) => Promise<void>
  api: <T = unknown>(path: string, method?: string, body?: unknown) => Promise<T>
}

type Fixtures = {
  databaseUrl: string
  startServer: (options: ServerOptions) => Promise<Backend>
  startProduct: (catalog?: string) => Promise<Instance>
  instance: Instance
  management: { origin: string }
}

export const test = base.extend<Fixtures>({
  // startServer 依赖此夹具，确保服务退出、连接释放后再删库。
  databaseUrl: async ({ browserName }, use) => {
    const url = postgresUrl()
    const admin = new SQL(url.href)
    const name = `stravia_webui_${browserName}_${randomUUID().replaceAll('-', '')}`
    try {
      const [version] = await admin`SHOW server_version_num`
      if (Math.floor(Number(version.server_version_num) / 10000) !== 18) throw new Error('E2E requires PostgreSQL 18')
      await admin`CREATE DATABASE ${admin(name)}`
      try {
        url.pathname = `/${name}`
        await use(url.href)
      } finally {
        await admin`DROP DATABASE ${admin(name)}`
      }
    } finally {
      await admin.close()
    }
  },
  startServer: async ({ browserName, databaseUrl }, use, testInfo) => {
    testInfo.setTimeout(120_000)
    const directory = await mkdtemp(join(tmpdir(), `stravia-${browserName}-`))
    let backend: Backend | undefined
    try {
      await use(async (options) => {
        if (backend) throw new Error('Server already running')
        backend = await launch(directory, options, databaseUrl)
        return backend
      })
    } finally {
      try {
        await backend?.stop()
      } finally {
        await rm(directory, { recursive: true, force: true, maxRetries: 6, retryDelay: 250 })
      }
    }
  },
  startProduct: async ({ startServer, context, page }, use) => {
    await isolateUpdateCheck(context)
    await context.addInitScript(() => {
      if (!localStorage.getItem('stravia-locale')) localStorage.setItem('stravia-locale', 'en-US')
      localStorage.setItem('stravia-sidebar-state', 'expanded')
    })
    await use(async (catalog) => {
      const backend = await startServer({ catalog })
      const origin = `http://127.0.0.1:${backend.port}`
      // 页面跳转会销毁文档；使用共享浏览器会话的请求上下文准备数据。
      const api = async <T>(path: string, method = 'GET', body?: unknown): Promise<T> => {
        const response = await context.request.fetch(`${origin}/api/v1${path}`, {
          method,
          headers: { 'content-type': 'application/json', 'x-stravia-csrf': '1', origin },
          data: body,
        })
        if (!response.ok()) throw new Error(`${method} ${path}: ${response.status()}`)
        return response.status() === 204 ? (undefined as T) : (await response.json()).data
      }
      const login = await backend.setup(origin)
      await page.goto(`${origin}/login`)
      await login(page)
      await expect(page).toHaveURL(`${origin}/projects/default`)
      const cli =
        process.env.STRAVIA_CLI_BINARY ??
        join(dirname(binary), process.platform === 'win32' ? 'stravia.exe' : 'stravia')
      return { origin, api, login, cli }
    })
  },
  instance: async ({ startProduct }, use) => use(await startProduct()),
  management: [
    async ({ baseURL, page, context, startServer }, use) => {
      if (!baseURL || new URL(baseURL).hostname !== '127.0.0.1')
        throw new Error('A local Playwright preview baseURL is required')
      const preview = new URL(baseURL)
      let backendPort = 0
      // Debug binaries have no embedded UI. Only management APIs go to the real
      // backend; static assets and SPA navigation use Playwright's existing preview.
      const proxy = createServer((incoming, outgoing) => {
        if (!incoming.url?.startsWith('/') || incoming.url.startsWith('//')) {
          outgoing.writeHead(403).end()
          return
        }
        if (incoming.url.startsWith('/local-upstream')) {
          outgoing
            .writeHead(200, { 'content-type': 'application/json' })
            .end(JSON.stringify({ object: 'list', data: [{ id: 'rpm-upstream', object: 'model', owned_by: 'local' }] }))
          return
        }
        const backendRequest = /^\/(api|v1|v1beta)(\/|\?|$)/.test(incoming.url)
        const port = backendRequest ? backendPort : Number(preview.port)
        const headers: typeof incoming.headers = { ...incoming.headers, host: `127.0.0.1:${port}` }
        delete headers.forwarded
        delete headers['x-forwarded-for']
        headers['x-forwarded-host'] = incoming.headers.host
        headers['x-forwarded-proto'] = 'http'
        const upstream = request(
          { hostname: '127.0.0.1', port, path: incoming.url, method: incoming.method, headers },
          (response) => {
            outgoing.writeHead(response.statusCode ?? 502, response.headers)
            response.pipe(outgoing)
          },
        )
        upstream.on('error', () => {
          if (outgoing.headersSent) outgoing.destroy()
          else outgoing.writeHead(502).end()
        })
        outgoing.on('close', () => upstream.destroy())
        incoming.pipe(upstream)
      })
      // Backend background catalog/update traffic must never reach production.
      proxy.on('connect', (_request, socket) => socket.end('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n'))
      try {
        proxy.listen(0, '127.0.0.1')
        await once(proxy, 'listening')
        const address = proxy.address()
        if (!address || typeof address === 'string') throw new Error('Expected TCP listener')
        const origin = `http://127.0.0.1:${address.port}`
        const backend = await startServer({ proxy: { url: origin, origins: [origin] } })
        backendPort = backend.port
        await context.addInitScript(() => {
          if (!localStorage.getItem('stravia-locale')) localStorage.setItem('stravia-locale', 'en-US')
        })
        await isolateUpdateCheck(context)
        const goto = (path: string) => page.goto(`${origin}${path}`)
        await goto('/setup')
        await expect(page.locator('#setup-token')).toBeVisible()
        const login = await backend.setup(origin)
        await goto('/login')
        await login(page)
        await expect(page.getByRole('main').getByRole('heading', { name: 'Default', exact: true })).toBeVisible()
        await use({ origin })
      } finally {
        await stopProxy(proxy)
      }
    },
    { timeout: 120_000 },
  ],
})
