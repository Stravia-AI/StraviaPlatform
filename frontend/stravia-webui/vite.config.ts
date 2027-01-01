import adapter from '@sveltejs/adapter-static'
import { copyFileSync, existsSync, realpathSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, isAbsolute, posix, relative, sep } from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'
import tailwindcss from '@tailwindcss/vite'
import { sveltekit } from '@sveltejs/kit/vite'
import { defineConfig, loadEnv, searchForWorkspaceRoot, type Plugin } from 'vite'

import { DEFAULT_BACKEND_PORT, parseBackendPort } from './scripts/dev-server-port.ts'
import manifest from './package.json' with { type: 'json' }

const dawnroofRoot = fileURLToPath(new URL('./vendor/dawnroof-ui/', import.meta.url))
const libRoot = fileURLToPath(new URL('./src/lib', import.meta.url))
const hostAliases = Object.entries(manifest.imports)
  .filter(([name]) => name.startsWith('#host/'))
  .map(([name, path]) => ({
    find: name.endsWith('/*') ? name.slice(0, -2) : new RegExp(`^${name}$`),
    replacement: fileURLToPath(new URL(path.replace(/\/\*$/, ''), import.meta.url)),
  }))

function cleanPath(id: string): string {
  const path = posix.normalize(id.split(/[?#]/, 1)[0].replaceAll('\\', '/'))
  return process.platform === 'win32' ? path.toLowerCase() : path
}

function boundaryPath(id: string): string {
  const file = id.split(/[?#]/, 1)[0]
  return cleanPath(isAbsolute(file) && existsSync(file) ? realpathSync(file) : file)
}

// Vite rewrites aliases before user plugins, so check the resolved file, not just the import spelling.
export function hostBoundaryPlugin(): Plugin {
  const sourceRoot = boundaryPath(fileURLToPath(new URL('./src/', import.meta.url))) + '/'
  const generatedRoot = boundaryPath(fileURLToPath(new URL('./.svelte-kit', import.meta.url))) + '/'
  const vendorRoot = boundaryPath(dawnroofRoot) + '/'
  const uiPackage = createRequire(`${dawnroofRoot}package.json`)
  const allowed = ['lib/host/', 'lib/components/ui/'].map((dir) => sourceRoot + dir)
  const message = 'External extensions must import #host/* instead of private host sources'
  return {
    name: 'stravia-host-boundary',
    enforce: 'pre',
    async resolveId(source, importer, options) {
      // 严格模式保留原包名，按 exports 解析。直接导入供应目录仍受下方边界检查。
      if (/^@dawnroof\/ui(?:[/?#]|$)/.test(source)) {
        if (/[?#]/.test(source) || source.endsWith('/package.json')) this.error(message)
        try {
          const file = realpathSync(uiPackage.resolve(source))
          const target = cleanPath(file)
          if (target.startsWith(vendorRoot) && !target.endsWith('/package.json')) return file
        } catch (cause) {
          this.error(`${message}: ${String(cause)}`)
        }
        this.error(message)
      }
      const from = importer && !importer.startsWith('\0') ? boundaryPath(importer) : undefined
      const external = from && !from.startsWith(sourceRoot) && !from.startsWith(generatedRoot)
      const resolve = (id: string) => this.resolve(id, importer, { ...options, skipSelf: true })
      if (/^#lib(?:[/?#]|$)/.test(source)) {
        if (external) this.error(message)
        return resolve(libRoot + source.slice(4))
      }
      if (!external) return null
      if (source.startsWith('#host/') || source.startsWith('#app-css/')) this.error(message)
      const result = await resolve(source)
      if (result) {
        const target = boundaryPath(result.id)
        if (target.startsWith(vendorRoot) && !from.startsWith(vendorRoot)) this.error(message)
        if (target.startsWith(sourceRoot) && !allowed.some((dir) => target.startsWith(dir))) this.error(message)
      }
      return result
    },
  }
}

const repositoryRoot = fileURLToPath(new URL('../..', import.meta.url))
const webuiRootFile = fileURLToPath(new URL('./src/lib/extensions/index.ts', import.meta.url))
const appCssFile = fileURLToPath(new URL('./src/app.css', import.meta.url))

// 桌面测试包含 native smoke bridge，不能覆盖服务端验收使用的生产资源。
const outputDirectory = process.env.STRAVIA_WEBUI_DIST ?? 'dist'
// The client and fallback HTML are built in separate Kit passes. Different timestamps
// make every failed chunk look like a redeploy and force an endless hard reload.
const buildId = (process.env.STRAVIA_WEBUI_BUILD_ID ??= Date.now().toString())

const customExtensionsPath = process.env.STRAVIA_WEBUI_EXTENSIONS
const extensionsEntry = customExtensionsPath
  ? fileURLToPath(new URL(customExtensionsPath, new URL('./', import.meta.url)))
  : fileURLToPath(new URL('./src/lib/extensions/ce-entry.ts', import.meta.url))
const extensionsDir = dirname(extensionsEntry)

/**
 * Allows build-time extension modules outside `frontend/stravia-webui` to resolve
 * shared workspace dependencies (`svelte`, `@lucide/svelte`, `@tanstack/svelte-query`, etc.)
 * from CE's `node_modules` without duplicating packages in the commercial repository.
 */
function extensionPackageFallbackPlugin(extDir: string, rootFile: string): Plugin {
  const prefix = extDir.endsWith(sep) ? extDir : `${extDir}${sep}`
  return {
    name: 'stravia-extension-package-fallback',
    async resolveId(source, importer, options) {
      if (
        !importer ||
        !importer.startsWith(prefix) ||
        source.startsWith('.') ||
        source.startsWith('/') ||
        source.startsWith('\0') ||
        source.startsWith('#') ||
        source.startsWith('$') ||
        source.startsWith('virtual:')
      ) {
        return null
      }
      return this.resolve(source, rootFile, { ...options, skipSelf: true })
    },
  }
}

/**
 * Registers external WebUI extension directories as a Tailwind v4 `@source` inside
 * `src/app.css` so extension utilities are compiled into the single CE `@layer utilities`.
 * Emitting a second `@tailwind utilities` stylesheet from an extension breaks CSS cascade
 * ordering (e.g., an extension `.hidden` overrides CE `@layer utilities` `.md:block`).
 */
export function extensionTailwindSourcePlugin(extDir: string, appCssPath: string) {
  const normalizedAppCss = appCssPath.replaceAll('\\', '/')
  const rawRelativeSource = relative(dirname(appCssPath), extDir).replaceAll('\\', '/')
  const normalizedSourcePath =
    rawRelativeSource.startsWith('.') || isAbsolute(rawRelativeSource) ? rawRelativeSource : `./${rawRelativeSource}`
  const sourceDirective = `@source ${JSON.stringify(normalizedSourcePath)};`

  return {
    name: 'stravia-extension-tailwind-source',
    enforce: 'pre',
    transform(this: void, code: string, id: string) {
      const cleanId = id.split('?', 1)[0]?.replaceAll('\\', '/')
      if (cleanId !== normalizedAppCss) return null
      const tokens = /@import\s+['"]@dawnroof\/ui\/tokens['"];/
      if (!tokens.test(code)) throw new Error('Missing Dawnroof token import in src/app.css')
      return code.replace(tokens, (match) => `${match}\n${sourceDirective}`)
    },
  } satisfies Plugin
}

/**
 * Strips legacy `.woff` and `.ttf` (`truetype`) fallbacks from KaTeX and Fontsource
 * `@font-face` declarations when a `woff2` source is already present. All target
 * browsers and desktop WebViews support WOFF2 natively, so keeping legacy formats
 * duplicates incompressible font assets inside the embedded WebUI bundle.
 */
export function stripLegacyFontFallbacks(css: string): string {
  return css.replace(/@font-face\s*\{[^}]*\}/g, (block) => {
    if (!/font-family\s*:\s*['"]?(?:KaTeX_|IBM Plex Sans\b|IBM Plex Mono\b)/.test(block)) return block
    if (!/format\(\s*['"]?woff2['"]?\s*\)/i.test(block)) return block
    return block.replace(/src\s*:([^;}]+)/gi, (srcMatch, rawValue: string) => {
      const kept = rawValue
        .split(/,(?![^(]*\))/)
        .map((part) => part.trim())
        .filter((part) => part.length > 0 && !/format\(\s*['"]?(?:woff|truetype)['"]?\s*\)/i.test(part))
      if (kept.length === 0) return srcMatch
      return `src:${kept.join(',')}`
    })
  })
}

function stripLegacyFontFallbacksPlugin(appCssPath: string): Plugin {
  const normalizedAppCss = appCssPath.replaceAll('\\', '/')
  return {
    name: 'stravia-strip-legacy-font-fallbacks',
    enforce: 'pre',
    transform(code, id) {
      const cleanId = id.split('?', 1)[0]?.replaceAll('\\', '/')
      if (!cleanId || !cleanId.endsWith('.css')) return null
      const isTarget = cleanId === normalizedAppCss || cleanId.includes('/katex/') || cleanId.includes('/@fontsource/')
      if (!isTarget) return null
      const transformed = stripLegacyFontFallbacks(code)
      return transformed === code ? null : { code: transformed, map: null }
    },
  }
}

export default defineConfig(({ mode }) => {
  const { STRAVIA_PORT, STRAVIA_STRICT_HOST_BOUNDARY } = loadEnv(mode, repositoryRoot, 'STRAVIA_')
  const strictHost = STRAVIA_STRICT_HOST_BOUNDARY === '1'
  const backendPort = parseBackendPort(STRAVIA_PORT ?? String(DEFAULT_BACKEND_PORT))

  return {
    envDir: repositoryRoot,
    resolve: {
      dedupe: [
        'svelte',
        'bits-ui',
        'mode-watcher',
        'svelte-sonner',
        '@tanstack/svelte-table',
        '@tanstack/svelte-virtual',
      ],
      alias: [
        // Tailwind 单独解析 CSS，需要保留精确别名；Vite 也只放行这个固定文件。
        {
          find: /^@dawnroof\/ui\/tokens$/,
          replacement: `${dawnroofRoot}tokens/tokens.css`,
          customResolver: (file) => file,
        },
        ...(strictHost
          ? []
          : [
              { find: /^@dawnroof\/ui$/, replacement: `${dawnroofRoot}src/index.ts` },
              { find: /^@dawnroof\/ui\/components\/(.+)$/, replacement: `${dawnroofRoot}src/components/$1.svelte` },
              { find: /^@dawnroof\/ui\/utils\/(.+)$/, replacement: `${dawnroofRoot}src/utils/$1.ts` },
              { find: /^@dawnroof\/ui\/ui\/(.+)$/, replacement: `${dawnroofRoot}src/ui/$1/index.ts` },
            ]),
        ...hostAliases,
        ...(strictHost ? [] : [{ find: '#lib', replacement: libRoot }]),
        { find: /^#app-css$/, replacement: appCssFile },
        { find: /^#webui-extensions$/, replacement: extensionsEntry },
      ],
    },
    plugins: [
      {
        name: 'stravia-appearance-init',
        configResolved() {
          copyFileSync(
            `${dawnroofRoot}tokens/appearance-init.js`,
            new URL('./static/appearance-init.js', import.meta.url),
          )
        },
      },
      ...(strictHost ? [hostBoundaryPlugin()] : []),
      ...(customExtensionsPath
        ? [
            extensionPackageFallbackPlugin(extensionsDir, webuiRootFile),
            extensionTailwindSourcePlugin(extensionsDir, appCssFile),
          ]
        : []),
      tailwindcss(),
      stripLegacyFontFallbacksPlugin(appCssFile),
      sveltekit({
        paths: { relative: false },
        adapter: adapter({ assets: outputDirectory, fallback: 'index.html', pages: outputDirectory }),
        // 产品更新沿用后端更新服务，不额外轮询静态部署版本。
        version: { name: buildId, pollInterval: 0 },
      }),
    ],
    build: {
      // Lazy-loaded mermaid bundles upstream elkjs (~1.46 MB) and parser (~629 kB); app chunks remain < 500 kB.
      chunkSizeWarningLimit: 1600,
      rolldownOptions: { checks: { pluginTimings: false } },
    },
    optimizeDeps: {
      include: ['style-to-object'],
      // Styled Svelte libraries must stay eligible for prebundling or cold starts can expose component source as virtual CSS.
      exclude: ['@lucide/svelte', '@tanstack/svelte-query', 'mode-watcher'],
    },
    server: {
      // Bun 在 localhost 的 IPv6 地址被占用后可能改绑 IPv4，导致两个实例仍使用同一端口。
      host: '127.0.0.1',
      port: 5173,
      ...(customExtensionsPath
        ? { fs: { allow: [searchForWorkspaceRoot(process.cwd()), repositoryRoot, extensionsDir] } }
        : {}),
      proxy: {
        '/api/v1': {
          target: `http://127.0.0.1:${backendPort}`,
          changeOrigin: true,
          configure(proxy) {
            proxy.on('proxyReq', (proxyReq, req) => {
              // Only this local HTTP proxy may declare the browser-facing entry.
              proxyReq.removeHeader('forwarded')
              proxyReq.setHeader('x-forwarded-proto', 'http')
              proxyReq.removeHeader('x-forwarded-host')
              if (req.headers.host) proxyReq.setHeader('x-forwarded-host', req.headers.host)
            })
          },
        },
        '/v1': { target: `http://127.0.0.1:${backendPort}`, changeOrigin: true },
        '/v1beta': { target: `http://127.0.0.1:${backendPort}`, changeOrigin: true },
      },
    },
  }
})
