// 本配置必须经 wdio bin 的 Node shim 运行（test:e2e:desktop 不得加 --bun）：
// Bun 1.4.x 对 expect@30 的 CJS/ESM 封装解析有误，AsymmetricMatcher 为
// undefined，expect-webdriverio 类继承会在加载期崩溃。
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { basename, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

import type { TauriCapabilities } from '@wdio/tauri-service'

const binaryName = process.platform === 'win32' ? 'stravia-desktop.exe' : 'stravia-desktop'
const appBinaryPath =
  process.env.STRAVIA_DESKTOP_E2E_BINARY ?? fileURLToPath(new URL(`../../target/debug/${binaryName}`, import.meta.url))
const runRootPrefix = 'stravia-desktop-e2e-'
const inheritedRunRoot = process.env.STRAVIA_DESKTOP_E2E_RUN_ROOT
const inheritedRelativePath = inheritedRunRoot ? relative(resolve(tmpdir()), resolve(inheritedRunRoot)) : ''
const inheritedRootIsSafe = Boolean(
  inheritedRunRoot &&
  inheritedRelativePath &&
  !isAbsolute(inheritedRelativePath) &&
  !inheritedRelativePath.startsWith('..') &&
  basename(inheritedRunRoot).startsWith(runRootPrefix),
)
const startupFailure = process.env.STRAVIA_DESKTOP_E2E_STARTUP_FAILURE
if (startupFailure && startupFailure !== 'legacy' && startupFailure !== 'database') {
  throw new Error('STRAVIA_DESKTOP_E2E_STARTUP_FAILURE must be legacy or database')
}

const ownsRunRoot = !inheritedRootIsSafe
const runRoot =
  inheritedRootIsSafe && inheritedRunRoot ? resolve(inheritedRunRoot) : mkdtempSync(join(tmpdir(), runRootPrefix))
const codexHome = join(runRoot, 'codex')
const windowsLocalAppData = join(runRoot, 'AppData', 'Local')
const windowsRoamingAppData = join(runRoot, 'AppData', 'Roaming')
const xdgDataHome = join(runRoot, 'xdg-data')
const xdgConfigHome = join(runRoot, 'xdg-config')
const xdgCacheHome = join(runRoot, 'xdg-cache')

try {
  mkdirSync(codexHome, { recursive: true })
  if (process.platform === 'win32') {
    mkdirSync(windowsLocalAppData, { recursive: true })
    mkdirSync(windowsRoamingAppData, { recursive: true })
  } else if (process.platform === 'linux') {
    mkdirSync(xdgDataHome, { recursive: true })
    mkdirSync(xdgConfigHome, { recursive: true })
    mkdirSync(xdgCacheHome, { recursive: true })
  }
  if (startupFailure && ownsRunRoot) {
    const fixtureDirectory = join(runRoot, 'data', ...(startupFailure === 'database' ? ['db'] : []))
    mkdirSync(fixtureDirectory, { recursive: true })
    writeFileSync(join(fixtureDirectory, 'gateway.db'), 'startup-recovery-fixture: preserve this data', { flag: 'wx' })
  }
} catch (error) {
  if (ownsRunRoot) {
    try {
      rmSync(runRoot, { recursive: true, force: true })
    } catch (cleanupError) {
      throw new AggregateError([error, cleanupError], `Failed to initialize and clean up ${runRoot}`, {
        cause: cleanupError,
      })
    }
  }
  throw error
}

process.env.STRAVIA_DESKTOP_E2E_RUN_ROOT = runRoot
process.env.STRAVIA_DESKTOP_E2E_BINARY = appBinaryPath
process.env.STRAVIA_DESKTOP_E2E_OWNS_RUN_ROOT = ownsRunRoot ? '1' : '0'
process.env.CODEX_HOME = codexHome
process.env.PI_CODING_AGENT_DIR = join(runRoot, '.pi', 'agent')
process.env.DSH_HOME = join(runRoot, '.dsh')
process.env.OPENCLAW_STATE_DIR = join(runRoot, '.openclaw')
process.env.HERMES_HOME = join(runRoot, '.hermes')
process.env.XDG_CONFIG_HOME = xdgConfigHome
// omp resolves the user directory directly; never let Connect Apply reach the operator’s profile.
// Windows SHGetKnownFolderPath (used by Tauri's app_data_dir/app_log_dir) expands
// %USERPROFILE%\AppData\{Local,Roaming} and fails if those directories do not exist.
if (process.platform === 'win32') {
  process.env.USERPROFILE = runRoot
  process.env.LOCALAPPDATA = windowsLocalAppData
  process.env.APPDATA = windowsRoamingAppData
} else {
  if (process.platform === 'linux' && process.env.DISPLAY && process.env.HOME && !process.env.XAUTHORITY) {
    process.env.XAUTHORITY = join(process.env.HOME, '.Xauthority')
  }
  process.env.HOME = runRoot
}
// 原生夹具的 manifest 属于此来源；不继承生产源，否则 Core 会按来源校验禁用下载。
process.env.STRAVIA_UPDATER_URL = 'https://updates.example.com'
// The Desktop process starts before the smoke test's local signed-release server.
// Preserve the selected origin across WDIO's launcher and worker processes.
if (!startupFailure && !process.env.STRAVIA_TEST_PLUGIN_MARKETPLACE_URL) {
  const { promise, resolve: resolvePort, reject } = Promise.withResolvers<number>()
  const listener = createServer()
  listener.once('error', reject)
  listener.listen(0, '127.0.0.1', () => {
    const address = listener.address()
    if (!address || typeof address === 'string') {
      listener.close()
      reject(new Error('Could not allocate marketplace fixture port'))
      return
    }
    listener.close((error) => (error ? reject(error) : resolvePort(address.port)))
  })
  process.env.STRAVIA_TEST_PLUGIN_MARKETPLACE_URL = `http://127.0.0.1:${await promise}`
}
// 恢复窗口不依赖业务数据根；测试仍将 WebView 配置隔离到可清理的临时目录。
if (process.platform === 'win32') {
  process.env.WEBVIEW2_USER_DATA_FOLDER = join(runRoot, 'webview')
} else if (process.platform === 'linux') {
  process.env.XDG_DATA_HOME = xdgDataHome
  process.env.XDG_CACHE_HOME = xdgCacheHome
}

const capabilities: TauriCapabilities[] = [{ browserName: 'tauri', 'tauri:options': { application: appBinaryPath } }]

export const config: WebdriverIO.Config = {
  runner: 'local',
  specs: startupFailure ? ['./e2e/desktop-startup.smoke.ts'] : ['./e2e/desktop.smoke.ts', './e2e/desktop-cli.smoke.ts'],
  maxInstances: 1,
  services: [
    [
      fileURLToPath(new URL('./e2e/desktop-service.ts', import.meta.url)),
      {
        appBinaryPath,
        driverProvider: 'embedded',
        embeddedPort: 4445,
        // Embedded WebDriver runs inside stravia-desktop via tauri-plugin-wdio-webdriver;
        // neither msedgedriver nor tauri-driver is used.
        autoDownloadEdgeDriver: false,
        autoInstallTauriDriver: false,
        captureBackendLogs: true,
        captureFrontendLogs: true,
        startTimeout: 180_000,
      },
    ],
  ],
  capabilities,
  framework: 'mocha',
  reporters: ['spec'],
  logLevel: 'warn',
  waitforTimeout: 10_000,
  connectionRetryTimeout: 90_000,
  connectionRetryCount: 1,
  // WDIO 在调用钩子前捕获 Mocha 的预算，钩子内部设置 timeout 无法覆盖该外层截止时间。
  mochaOpts: { ui: 'bdd', timeout: 180_000 },
}
