import { expect, test as base, type Page } from '@playwright/test'
import { spawn, type ChildProcess } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { createServer, request, type Server } from 'node:http'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { stripVTControlCharacters } from 'node:util'

import { isolateUpdateCheck } from './prepare-app'

const root = resolve(import.meta.dirname, '../../..')
const binary = resolve(
  process.env.STRAVIA_BINARY ??
    join(root, 'target/release', process.platform === 'win32' ? 'stravia-server.exe' : 'stravia-server'),
)
const password = 'correct horse battery staple'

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
  expect(result.status, `${method} ${path}: ${result.text}`).toBeGreaterThanOrEqual(200)
  expect(result.status, `${method} ${path}: ${result.text}`).toBeLessThan(300)
  return result.text ? (JSON.parse(result.text).data as T) : (undefined as T)
}

async function stopProxy(server: Server): Promise<void> {
  if (!server.listening) return
  const closed = new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())))
  server.closeAllConnections()
  await closed
}

export const test = base.extend<{ management: { origin: string } }>({
  management: [
    async ({ baseURL, page, context }, use, testInfo) => {
      if (!baseURL || new URL(baseURL).hostname !== '127.0.0.1')
        throw new Error('A local Playwright preview baseURL is required')
      const preview = new URL(baseURL)
      const directory = await mkdtemp(join(tmpdir(), 'stravia-management-browser-'))
      let backendPort = 0
      let backend: ChildProcess | undefined
      let backendClosed: Promise<void> | undefined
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
        const headers = { ...incoming.headers, host: `127.0.0.1:${port}` }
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
      let failure: unknown
      let failed = false
      const cleanupErrors: unknown[] = []
      try {
        proxy.listen(0, '127.0.0.1')
        await once(proxy, 'listening')
        const address = proxy.address()
        if (!address || typeof address === 'string') throw new Error('Expected TCP listener')
        const origin = `http://127.0.0.1:${address.port}`
        backend = spawn(
          binary,
          [
            '--host',
            '127.0.0.1',
            '--port',
            '0',
            '--log-level',
            'info',
            '--data-dir',
            directory,
            '--trusted-proxy',
            '127.0.0.1',
            '--admin-origin',
            origin,
          ],
          {
            cwd: directory,
            stdio: ['ignore', 'pipe', 'pipe'],
            env: {
              ...process.env,
              NO_COLOR: '1',
              HTTP_PROXY: origin,
              HTTPS_PROXY: origin,
              http_proxy: origin,
              https_proxy: origin,
              ALL_PROXY: origin,
              all_proxy: origin,
              NO_PROXY: '127.0.0.1,localhost,::1',
              no_proxy: '127.0.0.1,localhost,::1',
            },
          },
        )
        const serverProcess = backend
        backendClosed = new Promise<void>((resolve) => serverProcess.once('close', () => resolve()))
        const setupToken = await new Promise<string>((resolve, reject) => {
          let text = ''
          const safeLog = () =>
            text
              .replace(/(Stravia setup token:\s*)\S+/g, '$1[redacted]')
              .replace(/((?:setup_)?token=)[^&\s]+/g, '$1[redacted]')
          const deadline = setTimeout(() => finish(new Error(`Server readiness timed out: ${safeLog()}`)), 45_000)
          const finish = (error?: Error, token?: string) => {
            clearTimeout(deadline)
            serverProcess.stdout?.off('data', onData)
            serverProcess.stderr?.off('data', onData)
            serverProcess.off('error', onError)
            serverProcess.off('exit', onExit)
            if (error) reject(error)
            else resolve(token!)
          }
          const onData = (chunk: Buffer) => {
            text += stripVTControlCharacters(chunk.toString())
            const token = /Stravia setup token:\s*(\S+)/.exec(text)?.[1]
            const port = /Stravia Server listening[^\n]*127\.0\.0\.1:(\d+)/.exec(text)?.[1]
            if (token && port) {
              backendPort = Number(port)
              finish(undefined, token)
            }
          }
          const onError = (error: Error) => finish(error)
          const onExit = (code: number | null) =>
            finish(new Error(`Server exited before readiness (${code}): ${safeLog()}`))
          serverProcess.stdout?.on('data', onData)
          serverProcess.stderr?.on('data', onData)
          serverProcess.once('error', onError)
          serverProcess.once('exit', onExit)
        })
        testInfo.setTimeout(120_000)
        await context.addInitScript(() => {
          if (!localStorage.getItem('stravia-locale')) localStorage.setItem('stravia-locale', 'en-US')
        })
        await isolateUpdateCheck(context)
        const goto = (path: string) => page.goto(`${origin}${path}`)
        await goto('/setup')
        await expect(page.locator('#setup-token')).toBeVisible()
        await api(page, '/setup/claim', 'POST', { token: setupToken })
        await api(page, '/setup/complete', 'POST', {
          database: { backend: 'sqlite' },
          username: 'admin',
          password,
          client_base_url: origin,
        })
        await goto('/login')
        await page.locator('#admin-username').fill('admin')
        await page.locator('input[autocomplete="current-password"]').fill(password)
        await page.locator('button[type="submit"]').click()
        await expect(page.getByRole('main').getByRole('heading', { name: 'Default', exact: true })).toBeVisible()
        await use({ origin })
      } catch (error) {
        failed = true
        failure = error
      } finally {
        try {
          if (backend?.pid && backend.exitCode === null && backend.signalCode === null && !backend.kill()) {
            cleanupErrors.push(new Error(`Failed to stop server ${backend.pid}`))
          } else {
            await backendClosed
          }
        } catch (error) {
          cleanupErrors.push(error)
        }
        try {
          await stopProxy(proxy)
        } catch (error) {
          cleanupErrors.push(error)
        }
        try {
          await rm(directory, { recursive: true, force: true, maxRetries: 6, retryDelay: 250 })
        } catch (error) {
          cleanupErrors.push(error)
        }
      }
      if (failed && cleanupErrors.length)
        throw new AggregateError([failure, ...cleanupErrors], 'Management scenario and cleanup failed', {
          cause: failure,
        })
      if (failed) throw failure
      if (cleanupErrors.length) throw new AggregateError(cleanupErrors, 'Management scenario cleanup failed')
    },
    { timeout: 120_000 },
  ],
})
