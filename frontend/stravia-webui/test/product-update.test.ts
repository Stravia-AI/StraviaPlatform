import { rejects } from 'node:assert/strict'
import { describe, expect, test } from 'bun:test'

import {
  ProductUpdateController,
  isPrereleaseVersion,
  selectReleaseNotesLocale,
  supportsInAppInstallProgress,
} from '../src/lib/product-update'
import type {
  DesktopUpdateBridge,
  DesktopUpdateSnapshot,
  ReleaseNotesEntry,
  UpdateApi,
  UpdateChannel,
  UpdateStatus,
} from '../src/lib/product-update'

const available: UpdateStatus = {
  revision: 0,
  current_version: '1.0.0',
  channel: 'release',
  check_status: 'available',
  last_success_at: '2026-09-05T00:00:00Z',
  last_failure: null,
  available_update: {
    version: '1.2.0',
    published_at: '2026-09-04T00:00:00Z',
    release_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v1.2.0',
    manifest_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/download/v1.2.0/stravia-updater.json',
    download_available: true,
    download_error: null,
  },
  skipped: false,
  download_supported: false,
}

class FakeApi implements UpdateApi {
  checks = 0
  channelChanges: UpdateChannel[] = []
  failChannelChange: Error | null = null
  failNextCheck: Error | null = null
  nextGetResolver: ((status: UpdateStatus) => void) | null = null
  deferNextGet = false
  nextCheckResolver: ((status: UpdateStatus) => void) | null = null
  deferNextCheck = false
  status = structuredClone(available)

  get(): Promise<UpdateStatus> {
    if (this.deferNextGet) {
      this.deferNextGet = false
      const { promise, resolve } = Promise.withResolvers<UpdateStatus>()
      this.nextGetResolver = resolve
      return promise
    }
    return Promise.resolve(structuredClone(this.status))
  }

  check(): Promise<UpdateStatus> {
    this.checks += 1
    if (this.failNextCheck) {
      const error = this.failNextCheck
      this.failNextCheck = null
      return Promise.reject(error)
    }
    if (this.deferNextCheck) {
      this.deferNextCheck = false
      const { promise, resolve } = Promise.withResolvers<UpdateStatus>()
      this.nextCheckResolver = resolve
      return promise
    }
    return Promise.resolve(structuredClone(this.status))
  }

  setChannel(channel: UpdateChannel): Promise<UpdateStatus> {
    this.channelChanges.push(channel)
    if (this.failChannelChange) {
      const error = this.failChannelChange
      this.failChannelChange = null
      return Promise.reject(error)
    }
    this.status = {
      ...this.status,
      channel,
      check_status: 'idle',
      last_success_at: null,
      last_failure: null,
      available_update: null,
      skipped: false,
    }
    return Promise.resolve(structuredClone(this.status))
  }

  skip(version: string | null): Promise<UpdateStatus> {
    this.status.skipped = version === this.status.available_update?.version
    return Promise.resolve(structuredClone(this.status))
  }
}

class FakeDesktop implements DesktopUpdateBridge {
  installs = 0

  snapshot(): Promise<DesktopUpdateSnapshot> {
    return Promise.resolve({ phase: 'idle', target_version: null, downloaded_bytes: 0, total_bytes: null, error: null })
  }

  download(version: string): Promise<DesktopUpdateSnapshot> {
    return Promise.resolve({
      phase: 'downloaded',
      target_version: version,
      downloaded_bytes: 42,
      total_bytes: 42,
      error: null,
    })
  }

  install(): Promise<void> {
    this.installs += 1
    return Promise.resolve()
  }

  onProgress(): Promise<() => void> {
    return Promise.resolve(() => undefined)
  }
}

describe('ProductUpdateCoordinator', () => {
  test('Windows leaves install progress to the native NSIS window', () => {
    expect(supportsInAppInstallProgress('Windows NT 10.0')).toBeFalse()
    expect(supportsInAppInstallProgress('X11; Linux x86_64')).toBeTrue()
    expect(supportsInAppInstallProgress('Macintosh; Intel Mac OS X 10_15_7')).toBeTrue()
  })

  test('automatic checks notify once per session and exact skip keeps Settings state', async () => {
    const api = new FakeApi()
    const coordinator = new ProductUpdateController(api)

    await coordinator.automaticCheck()
    expect(coordinator.notification?.version).toBe('1.2.0')
    coordinator.dismissNotification()
    await coordinator.automaticCheck()
    expect(api.checks).toBe(1)
    expect(coordinator.notification).toBeNull()

    await coordinator.skipAvailableVersion()
    expect(coordinator.status?.available_update?.version).toBe('1.2.0')
    expect(coordinator.status?.skipped).toBeTrue()
  })

  test('manual check keeps an open notification synced without reopening a dismissed one', async () => {
    const api = new FakeApi()
    const coordinator = new ProductUpdateController(api)

    await coordinator.automaticCheck()
    expect(coordinator.notification?.version).toBe('1.2.0')

    api.status = {
      ...structuredClone(available),
      available_update: { ...structuredClone(available.available_update!), version: '1.3.0' },
    }
    expect(await coordinator.manualCheck()).toBe('available')
    expect(coordinator.notification?.version).toBe('1.3.0')

    api.status = { ...structuredClone(available), check_status: 'up-to-date', available_update: null }
    expect(await coordinator.manualCheck()).toBe('up-to-date')
    expect(coordinator.notification).toBeNull()

    api.status = structuredClone(available)
    expect(await coordinator.manualCheck()).toBe('available')
    expect(coordinator.notification).toBeNull()
  })

  test('manual check reports up-to-date and failures while automatic failures stay quiet', async () => {
    const api = new FakeApi()
    api.status = { ...available, check_status: 'up-to-date', available_update: null }
    const coordinator = new ProductUpdateController(api)

    const upToDate = await coordinator.manualCheck()
    expect(upToDate).toBe('up-to-date')

    api.status = {
      ...api.status,
      check_status: 'error',
      last_failure: { code: 'UPDATE_REQUEST_FAILED', message: 'offline', attempted_at: '2026-09-05T00:00:00Z' },
    }
    expect(await coordinator.manualCheck()).toBe('error')
    coordinator.dismissNotification()
    await coordinator.automaticCheck()
    expect(coordinator.notification).toBeNull()
  })

  test('a newer discovery keeps the downloaded version installable after choosing later', async () => {
    const api = new FakeApi()
    api.status.download_supported = true
    const desktop = new FakeDesktop()
    const coordinator = new ProductUpdateController(api, desktop)
    await coordinator.load()

    await coordinator.downloadAvailableUpdate()
    expect(coordinator.state.targetVersion).toBe('1.2.0')
    expect(coordinator.state.installPromptOpen).toBeTrue()
    coordinator.dismissInstallPrompt()

    api.status.available_update = {
      ...api.status.available_update!,
      version: '1.3.0',
      release_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v1.3.0',
    }
    await coordinator.manualCheck()
    expect(coordinator.state.targetVersion).toBe('1.2.0')
    expect(coordinator.state.downloadedReleaseUrl).toBe(available.available_update!.release_url)

    coordinator.requestInstallPrompt()
    expect(coordinator.state.installPromptOpen).toBeTrue()
    await coordinator.installDownloadedUpdate()
    expect(desktop.installs).toBe(1)
  })

  test('detects prerelease versions without confusing build metadata', () => {
    expect(isPrereleaseVersion('0.8.0-beta.1')).toBeTrue()
    expect(isPrereleaseVersion('0.8.0-beta.1+build.4')).toBeTrue()
    expect(isPrereleaseVersion('0.8.0')).toBeFalse()
    expect(isPrereleaseVersion('0.8.0+build-4')).toBeFalse()
  })

  test('switching from beta to release clears downloaded prerelease state and drops stale in-flight checks', async () => {
    const api = new FakeApi()
    api.status = {
      ...structuredClone(available),
      current_version: '0.8.0-beta.1',
      channel: 'beta',
      download_supported: true,
      available_update: { ...structuredClone(available.available_update!), version: '0.8.0-beta.2' },
    }
    const desktop = new FakeDesktop()
    const coordinator = new ProductUpdateController(api, desktop)
    await coordinator.load()

    await coordinator.downloadAvailableUpdate()
    expect(coordinator.state.phase).toBe('downloaded')
    expect(coordinator.state.targetVersion).toBe('0.8.0-beta.2')

    const switched = await coordinator.setChannel('release')
    expect(switched.channel).toBe('release')
    expect(coordinator.state.phase).toBe('idle')
    expect(coordinator.state.targetVersion).toBeNull()
    expect(coordinator.state.installPromptOpen).toBeFalse()

    // 旧检查在切换通道后才返回时，不得覆盖新通道状态。
    api.deferNextCheck = true
    const staleCheck = coordinator.silentCheck()
    const staleSnapshot = structuredClone(api.status)
    await coordinator.setChannel('beta')
    api.nextCheckResolver?.({ ...staleSnapshot, channel: 'release', check_status: 'up-to-date' })
    await staleCheck
    expect(coordinator.status?.channel).toBe('beta')
    expect(coordinator.status?.check_status).toBe('idle')
  })

  test('channel save failure preserves server-confirmed channel', async () => {
    const api = new FakeApi()
    const coordinator = new ProductUpdateController(api)
    await coordinator.load()

    api.failChannelChange = new Error('storage unavailable')
    await rejects(() => coordinator.setChannel('beta'), /storage unavailable/)
    expect(coordinator.status?.channel).toBe('release')
  })

  test('selectReleaseNotesLocale matches zh-CN and en, falling back cleanly for legacy notes', () => {
    const bilingual: ReleaseNotesEntry = {
      version: '0.8.0',
      tag_name: 'v0.8.0',
      prerelease: false,
      published_at: '2026-12-01T00:00:00Z',
      release_url: 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v0.8.0',
      format: 'bilingual-v1',
      default_locale: 'en',
      locales: { 'zh-CN': '## 更新亮点\n\n- 中文说明', en: '## Highlights\n\n- English notes' },
    }
    expect(selectReleaseNotesLocale(bilingual, 'zh-CN')).toEqual({
      locale: 'zh-CN',
      fallback: false,
      markdown: '## 更新亮点\n\n- 中文说明',
    })
    expect(selectReleaseNotesLocale(bilingual, 'en-US')).toEqual({
      locale: 'en',
      fallback: false,
      markdown: '## Highlights\n\n- English notes',
    })

    const legacy: ReleaseNotesEntry = {
      ...bilingual,
      format: 'legacy',
      locales: { en: '### Added\n\n- Legacy English notes' },
    }
    expect(selectReleaseNotesLocale(legacy, 'zh-CN')).toEqual({
      locale: 'en',
      fallback: true,
      markdown: '### Added\n\n- Legacy English notes',
    })
  })

  test('notes dialog open/close state notifies listeners', () => {
    const api = new FakeApi()
    const snapshots: Array<string | null> = []
    const coordinator = new ProductUpdateController(api, null, (snapshot) => {
      snapshots.push(snapshot.notesDialog?.version ?? null)
    })

    coordinator.openNotesDialog('1.2.0', 'https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v1.2.0')
    expect(coordinator.notesDialog?.version).toBe('1.2.0')
    coordinator.closeNotesDialog()
    expect(coordinator.notesDialog).toBeNull()
    expect(snapshots).toEqual(['1.2.0', null])
  })

  test('automaticCheck failure recovers from checking phase and preserves loaded version', async () => {
    const api = new FakeApi()
    api.status = {
      ...structuredClone(available),
      current_version: '0.7.9',
      check_status: 'idle',
      last_success_at: null,
      available_update: null,
    }
    const coordinator = new ProductUpdateController(api)
    await coordinator.load()
    expect(coordinator.status?.current_version).toBe('0.7.9')

    api.failNextCheck = new Error('gateway timeout')
    await coordinator.automaticCheck()
    expect(coordinator.state.phase).toBe('idle')
    expect(coordinator.status?.current_version).toBe('0.7.9')

    api.status = { ...api.status, check_status: 'up-to-date', last_success_at: '2026-12-01T00:00:00Z' }
    expect(await coordinator.manualCheck()).toBe('up-to-date')
    expect(coordinator.state.phase).toBe('up-to-date')
  })

  test('load resolving during an in-flight check populates status without clearing checking phase', async () => {
    const api = new FakeApi()
    api.status = {
      ...structuredClone(available),
      current_version: '0.7.9',
      check_status: 'idle',
      last_success_at: null,
      available_update: null,
    }
    const coordinator = new ProductUpdateController(api)

    api.deferNextGet = true
    api.deferNextCheck = true
    const loadPromise = coordinator.load()
    const checkPromise = coordinator.manualCheck()
    expect(coordinator.state.phase).toBe('checking')

    api.nextGetResolver?.(structuredClone(api.status))
    await loadPromise
    expect(coordinator.status?.current_version).toBe('0.7.9')
    expect(coordinator.state.phase).toBe('checking')

    api.nextCheckResolver?.({ ...structuredClone(api.status), check_status: 'up-to-date' })
    expect(await checkPromise).toBe('up-to-date')
    expect(coordinator.state.phase).toBe('up-to-date')
  })

  for (const phase of ['downloading', 'downloaded'] as const) {
    test(`restoring ${phase} after a 401 does not replay the initial status read`, async () => {
      const api = new FakeApi()
      let reads = 0
      api.get = () => {
        reads++
        return Promise.reject(Object.assign(new Error('Unauthorized'), { status: 401 }))
      }
      const desktop = new FakeDesktop()
      desktop.snapshot = () =>
        Promise.resolve({ phase, target_version: '1.2.0', downloaded_bytes: 42, total_bytes: 42, error: null })
      const coordinator = new ProductUpdateController(api, desktop)
      await coordinator.load()
      const stop = await coordinator.connectDesktopBridge()
      expect(coordinator.state.phase).toBe(phase)
      await coordinator.automaticCheck()
      stop()
      expect(reads).toBe(1)
      expect(api.checks).toBe(0)
    })
  }
  test('reconnecting mid-download transitions to downloaded or error via desktop state events', async () => {
    const api = new FakeApi()
    let emitState: ((snapshot: DesktopUpdateSnapshot) => void) | null = null
    let stateUnlistened = false
    let progressUnlistened = false
    const desktop: DesktopUpdateBridge = {
      snapshot: () =>
        Promise.resolve({
          phase: 'downloading',
          target_version: '1.2.0',
          downloaded_bytes: 16,
          total_bytes: 64,
          error: null,
        }),
      download: () => Promise.reject(new Error('not expected')),
      install: () => Promise.resolve(),
      onProgress: () =>
        Promise.resolve(() => {
          progressUnlistened = true
        }),
      onState: (listener) => {
        emitState = listener
        return Promise.resolve(() => {
          stateUnlistened = true
        })
      },
    }

    const coordinator = new ProductUpdateController(api, desktop)
    const disconnect = await coordinator.connectDesktopBridge()
    expect(coordinator.state.phase).toBe('downloading')
    expect(coordinator.state.targetVersion).toBe('1.2.0')

    emitState!({ phase: 'downloaded', target_version: '1.2.0', downloaded_bytes: 64, total_bytes: 64, error: null })
    expect(coordinator.state.phase).toBe('downloaded')
    expect(coordinator.state.installPromptOpen).toBeTrue()

    emitState!({
      phase: 'error',
      target_version: '1.2.0',
      downloaded_bytes: 0,
      total_bytes: null,
      error: 'signature verification failed',
    })
    expect(coordinator.state.phase).toBe('error')
    expect(coordinator.state.error).toBe('signature verification failed')
    expect(coordinator.state.installPromptOpen).toBeFalse()

    disconnect()
    expect(stateUnlistened).toBeTrue()
    expect(progressUnlistened).toBeTrue()
  })
})
