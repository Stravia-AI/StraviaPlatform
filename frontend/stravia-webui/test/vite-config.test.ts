import { afterEach, describe, expect, test } from 'bun:test'
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises'
import { createServer as createNetServer, type AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { build, createServer, type ViteDevServer } from 'vite'
import { parseBackendPort, resolveAvailableBackendPort } from '../scripts/dev-server-port.ts'
import config, { extensionTailwindSourcePlugin, stripLegacyFontFallbacks } from '../vite.config'

for (const strict of [false, true]) {
  test(`host boundary: ${strict ? 'strict' : 'default'} resolution and builds`, async () => {
    const previous = process.env.STRAVIA_STRICT_HOST_BOUNDARY
    if (strict) process.env.STRAVIA_STRICT_HOST_BOUNDARY = '1'
    else delete process.env.STRAVIA_STRICT_HOST_BOUNDARY
    try {
      if (typeof config !== 'function') throw new Error('Expected a mode-aware Vite config')
      const { resolve, plugins } = config({ command: 'serve', mode: 'development' })
      const boundary = plugins?.filter(
        (plugin) => plugin && 'name' in plugin && plugin.name === 'stravia-host-boundary',
      )
      const external = join(import.meta.dir, '../../custom/index.ts')
      const server = await createServer({
        configFile: false,
        resolve,
        plugins: boundary,
        server: { middlewareMode: true, watch: null },
        optimizeDeps: { noDiscovery: true },
      })
      try {
        const resolver = server.environments.client.pluginContainer
        if (strict) {
          for (const [source, file] of [
            ['@dawnroof/ui/ui/button', 'src/ui/button/index.ts'],
            ['@dawnroof/ui', 'src/index.ts'],
            ['@dawnroof/ui/components/route-page', 'src/components/route-page.svelte'],
            ['@dawnroof/ui/utils/clock', 'src/utils/clock.ts'],
            ['@dawnroof/ui/tokens', 'tokens/tokens.css'],
          ]) {
            expect((await resolver.resolveId(source, external))?.id).toEndWith(`/vendor/dawnroof-ui/${file}`)
          }
          for (const source of [
            '@dawnroof/ui/ui/button?raw',
            '@dawnroof/ui/package.json',
            '@dawnroof/ui/src/index.ts',
            '@dawnroof/ui/utils/../../../../src/lib/auth',
            '../stravia-webui/vendor/dawnroof-ui/src/ui/button/index.ts',
            '#lib/auth.js',
            '#lib?raw',
            '#lib#fragment',
            '#host/ui/../../auth.js',
            '#host/slots/../../auth.js',
            '#app-css/../lib/auth.js',
            '../stravia-webui/src/lib/auth.js',
            '/src/lib/auth.ts',
            join(import.meta.dir, '../src/lib/auth.ts'),
          ]) {
            for (const suffix of ['', '?raw']) {
              const blocked = await resolver.resolveId(source + suffix, external).catch((error: unknown) => error)
              expect(blocked, source + suffix).toBeInstanceOf(Error)
              expect(String(blocked)).toContain('#host/')
            }
          }
        } else {
          expect((await resolver.resolveId('#lib/auth.js', external))?.id).toEndWith('/src/lib/auth.ts')
        }
        for (const internal of [join(import.meta.dir, '../.svelte-kit/generated/app.js'), '\0generated']) {
          expect((await resolver.resolveId('#lib/auth.js', internal))?.id).toEndWith('/src/lib/auth.ts')
        }
        expect((await resolver.resolveId('#lib/auth.js', join(import.meta.dir, '../src/app.ts')))?.id).toEndWith(
          '/src/lib/auth.ts',
        )
        for (const name of ['slots', 'runtime', 'client', 'i18n', 'components', 'editors']) {
          expect((await resolver.resolveId(`#host/${name}`, external))?.id).toEndWith(`/host/${name}.ts`)
        }
        expect((await resolver.resolveId('#host/ui/button/index.js', external))?.id).toEndWith('/ui/button/index.ts')
      } finally {
        await server.close()
      }
      for (const entry of [
        "import '#lib/auth.js'",
        "void import('/src/lib/auth.ts?raw')",
        "void import('#host/ui/../../auth.js')",
      ]) {
        const result = await build({
          configFile: false,
          logLevel: 'silent',
          resolve,
          plugins: [
            boundary,
            {
              name: 'fixture',
              resolveId(id) {
                if (id === external) return id
              },
              load(id) {
                if (id === external) return entry
                if (id.endsWith('/src/lib/auth.ts')) return 'export const value = 1'
              },
            },
          ],
          build: { write: false, rolldownOptions: { input: external } },
        }).catch((error: unknown) => error)
        if (strict) expect(String(result)).toContain('#host/')
        else expect(result).not.toBeInstanceOf(Error)
      }
    } finally {
      if (previous === undefined) delete process.env.STRAVIA_STRICT_HOST_BOUNDARY
      else process.env.STRAVIA_STRICT_HOST_BOUNDARY = previous
    }
  })
}

test('extension utilities share the host token stylesheet', async () => {
  const css = join(import.meta.dir, '../src/app.css')
  const source = await Bun.file(css).text()
  const plugin = extensionTailwindSourcePlugin(join(import.meta.dir, '../../custom'), css)
  expect(plugin.transform(source, css + '?direct')).toContain('@source "../../custom";')
  expect(plugin.transform(source, css + '.other')).toBeNull()
})

const originalPort = process.env.STRAVIA_PORT

afterEach(() => {
  if (originalPort === undefined) {
    delete process.env.STRAVIA_PORT
  } else {
    process.env.STRAVIA_PORT = originalPort
  }
})

describe('Vite development proxy', () => {
  test('prefers the current STRAVIA_PORT over the repository .env value', () => {
    process.env.STRAVIA_PORT = '45678'

    expect(typeof config).toBe('function')
    if (typeof config !== 'function') {
      throw new Error('expected a mode-aware Vite config')
    }

    const resolved = config({ command: 'serve', mode: 'development', isSsrBuild: false, isPreview: false })
    const proxies = ['/api/v1', '/v1', '/v1beta'].map((path) => resolved.server?.proxy?.[path])

    for (const proxy of proxies) {
      expect(proxy).toBeObject()
      if (!proxy || typeof proxy === 'string') {
        throw new Error('expected an object proxy configuration')
      }
      expect(proxy.target).toBe('http://127.0.0.1:45678')
    }
  })

  test.each(['0', '65536', '1.5', 'abc'])('rejects invalid STRAVIA_PORT %s at config load', (port) => {
    process.env.STRAVIA_PORT = port
    if (typeof config !== 'function') {
      throw new Error('expected a mode-aware Vite config')
    }
    expect(() => config({ command: 'serve', mode: 'development' })).toThrow(
      'STRAVIA_PORT must be an integer between 1 and 65535',
    )
  })

  test('keeps concurrent development frontends on separate reachable ports', async () => {
    if (typeof config !== 'function') {
      throw new Error('expected a mode-aware Vite config')
    }
    const development = config({ command: 'serve', mode: 'development', isSsrBuild: false, isPreview: false })
    const directory = await mkdtemp(join(tmpdir(), 'stravia-vite-workspaces-'))
    const servers: ViteDevServer[] = []

    async function start(workspace: string, port: number): Promise<URL> {
      const root = join(directory, workspace)
      await mkdir(root)
      await writeFile(join(root, 'index.html'), `<h1>${workspace}</h1>`)
      const server = await createServer({
        configFile: false,
        root,
        logLevel: 'silent',
        server: { ...development.server, port },
      })
      servers.push(server)
      await server.listen()
      const origin = server.resolvedUrls?.local[0]
      if (!origin) throw new Error('development frontend has no local URL')
      return new URL(origin)
    }

    try {
      const first = await start('first-workspace', 0)
      const second = await start('second-workspace', Number(first.port))

      expect(second.port).not.toBe(first.port)
      expect(await (await fetch(first)).text()).toContain('<h1>first-workspace</h1>')
      expect(await (await fetch(second)).text()).toContain('<h1>second-workspace</h1>')
    } finally {
      for (const server of servers.reverse()) await server.close()
      await rm(directory, { recursive: true, force: true })
    }
  })

  test('falls back to the next free backend port when the requested port is occupied', async () => {
    const occupant = createNetServer()
    const listenReady = Promise.withResolvers<number>()
    occupant.once('error', listenReady.reject)
    occupant.listen({ host: '127.0.0.1', port: 0, exclusive: true }, () => {
      const address = occupant.address() as AddressInfo | null
      if (!address) {
        listenReady.reject(new Error('occupied server has no bound address'))
        return
      }
      listenReady.resolve(address.port)
    })

    const occupiedPort = await listenReady.promise
    try {
      const resolvedPort = await resolveAvailableBackendPort('127.0.0.1', occupiedPort)
      expect(resolvedPort).toBeGreaterThan(occupiedPort)
      expect(resolvedPort).toBeLessThanOrEqual(65535)
    } finally {
      const closed = Promise.withResolvers<void>()
      occupant.close((error) => {
        if (error) {
          closed.reject(error)
          return
        }
        closed.resolve()
      })
      await closed.promise
    }
  })

  test('keeps the requested backend port when it is available and rejects invalid ports', async () => {
    const probe = createNetServer()
    const listenReady = Promise.withResolvers<number>()
    probe.once('error', listenReady.reject)
    probe.listen({ host: '127.0.0.1', port: 0, exclusive: true }, () => {
      const address = probe.address() as AddressInfo | null
      if (!address) {
        listenReady.reject(new Error('probe server has no bound address'))
        return
      }
      listenReady.resolve(address.port)
    })
    const freePort = await listenReady.promise
    const closed = Promise.withResolvers<void>()
    probe.close((error) => {
      if (error) {
        closed.reject(error)
        return
      }
      closed.resolve()
    })
    await closed.promise

    expect(await resolveAvailableBackendPort('127.0.0.1', freePort)).toBe(freePort)
    expect(() => parseBackendPort('0')).toThrow('STRAVIA_PORT must be an integer between 1 and 65535')
    expect(() => parseBackendPort('abc')).toThrow('STRAVIA_PORT must be an integer between 1 and 65535')
  })
})

describe('stripLegacyFontFallbacks', () => {
  test('drops woff and truetype fallbacks from KaTeX and bundled UI fonts when woff2 is present', () => {
    const css = [
      `@font-face{font-family:KaTeX_AMS;src:url(fonts/KaTeX_AMS-Regular.woff2) format("woff2"),url(fonts/KaTeX_AMS-Regular.woff) format("woff"),url(fonts/KaTeX_AMS-Regular.ttf) format("truetype")}`,
      `@font-face { font-family: 'IBM Plex Sans'; font-weight: 400; src: url(./files/ibm-plex-sans-latin-400-normal.woff2) format('woff2'), url(./files/ibm-plex-sans-latin-400-normal.woff) format('woff'); }`,
      `@font-face { font-family: 'IBM Plex Sans'; font-weight: 600; src: url(./files/ibm-plex-sans-latin-600-normal.woff2) format('woff2'), url(./files/ibm-plex-sans-latin-600-normal.woff) format('woff'); }`,
      `@font-face { font-family: 'IBM Plex Mono'; font-weight: 400; src: url(./files/ibm-plex-mono-latin-400-normal.woff2) format('woff2'), url(./files/ibm-plex-mono-latin-400-normal.woff) format('woff'); }`,
    ].join('\n')

    const result = stripLegacyFontFallbacks(css)
    expect(result).toContain('url(fonts/KaTeX_AMS-Regular.woff2) format("woff2")')
    expect(result).toContain("url(./files/ibm-plex-sans-latin-400-normal.woff2) format('woff2')")
    expect(result).toContain("url(./files/ibm-plex-sans-latin-600-normal.woff2) format('woff2')")
    expect(result).toContain("url(./files/ibm-plex-mono-latin-400-normal.woff2) format('woff2')")
    expect(result).not.toContain('.woff)')
    expect(result).not.toContain('.ttf)')
    expect(result).not.toContain('truetype')
  })

  test('preserves unrelated fonts and rules without a woff2 source', () => {
    const unrelated = `@font-face { font-family: 'OtherFont'; src: url(a.woff2) format('woff2'), url(a.woff) format('woff'); }`
    const noWoff2 = `@font-face { font-family: 'IBM Plex Mono'; src: url(a.woff) format('woff'), url(a.ttf) format('truetype'); }`

    expect(stripLegacyFontFallbacks(unrelated)).toBe(unrelated)
    expect(stripLegacyFontFallbacks(noWoff2)).toBe(noWoff2)
  })
})
