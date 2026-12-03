import { afterEach, describe, expect, test } from 'bun:test'

import {
  asDesktopWorkerError,
  checkDesktopWorkerCoreUpdate,
  DESKTOP_WORKER_STATE_CHANGED_EVENT,
  desktopWorkerProgressPercent,
  detectLastExitKind,
  disableDesktopWorker,
  enableDesktopWorker,
  getDesktopWorkerState,
  hasBrowserCapabilitySignal,
  importDesktopWorkerOfflinePackage,
  installDesktopWorkerCoreUpdate,
  isDesktopWorkerAvailable,
  isMacOsManagedSidecar,
  openDesktopWorkerLogs,
  pickDesktopWorkerPath,
  restartDesktopWorker,
  subscribeDesktopWorkerState,
  type DesktopWorkerState,
} from '../src/lib/desktop-worker.js'

const originalWindow = globalThis.window

function installMockTauri(
  invokeImpl: (cmd: string, args?: Record<string, unknown>) => unknown,
  listeners: Map<string, Array<(event: { event: string; payload: unknown }) => void>> = new Map(),
) {
  let nextCallbackId = 1
  const callbacks = new Map<number, (payload: unknown) => void>()

  const host = {
    __TAURI_INTERNALS__: {
      transformCallback(callback: (payload: unknown) => void) {
        const id = nextCallbackId++
        callbacks.set(id, callback)
        return id
      },
      unregisterCallback(id: number) {
        callbacks.delete(id)
      },
      invoke(cmd: string, args?: Record<string, unknown>) {
        if (cmd === 'plugin:event|listen') {
          const eventName = typeof args?.event === 'string' ? args.event : ''
          const handlerId = Number(args?.handler ?? 0)
          const cb = callbacks.get(handlerId)
          if (cb) {
            const list = listeners.get(eventName) ?? []
            list.push((ev) => cb(ev))
            listeners.set(eventName, list)
          }
          return Promise.resolve(handlerId)
        }
        if (cmd === 'plugin:event|unlisten') {
          const eventName = typeof args?.event === 'string' ? args.event : ''
          listeners.delete(eventName)
          return Promise.resolve(null)
        }
        return Promise.resolve(invokeImpl(cmd, args))
      },
    },
    __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
  }

  Object.defineProperty(globalThis, 'window', { value: host, configurable: true, writable: true })

  return {
    emit(eventName: string, payload: unknown) {
      for (const listener of listeners.get(eventName) ?? []) {
        listener({ event: eventName, payload })
      }
    },
  }
}

afterEach(() => {
  Object.defineProperty(globalThis, 'window', { value: originalWindow, configurable: true, writable: true })
})

const SAMPLE_STATE: DesktopWorkerState = {
  enabled: true,
  process_state: 'running',
  worker_id: 'wrk_local_1',
  installed_core_version: '0.8.0',
  runtime_root: '/home/user/.local/share/stravia/worker-runtime',
  disk_usage_breakdown: {
    worker_core: 42_000_000,
    engine_audio: 18_000_000,
    iris_bundle: 0,
    models: 120_000_000,
    worker_state: 4_000_000,
  },
  last_exit_error: null,
  log_path: '/home/user/.local/share/stravia/worker-state/logs/worker.log',
  consecutive_crash_count: 0,
  operation_progress: null,
}

describe('desktop-worker IPC bridge', () => {
  test('rejects desktop-only commands outside Tauri runtime', async () => {
    Object.defineProperty(globalThis, 'window', { value: {}, configurable: true, writable: true })
    expect(isDesktopWorkerAvailable()).toBe(false)
    await Promise.resolve(expect(getDesktopWorkerState()).rejects.toMatchObject({ code: 'DESKTOP_ONLY' }))
    await Promise.resolve(expect(enableDesktopWorker()).rejects.toMatchObject({ code: 'DESKTOP_ONLY' }))
  })

  test('invokes all Ticket 05 Tauri IPC commands with exact backend argument shapes', async () => {
    const calls: Array<{ cmd: string; args?: Record<string, unknown> }> = []
    installMockTauri((cmd, args) => {
      calls.push({ cmd, args })
      if (cmd === 'pick_desktop_worker_path') return '/tmp/pkg.tar.gz'
      if (cmd === 'check_desktop_worker_core_update') {
        return {
          channel: 'release',
          platform: 'linux-x86_64',
          current_version: '0.8.0',
          latest_version: '0.8.1',
          update_available: true,
          artifact_sha256: 'abc',
        }
      }
      if (cmd === 'install_desktop_worker_core_update') {
        return {
          state: SAMPLE_STATE,
          installed_version: '0.8.1',
          previous_version: '0.8.0',
          rolled_back: false,
          old_version_cleaned: true,
        }
      }
      if (cmd === 'import_desktop_worker_offline_package') {
        return {
          package_kind: 'worker_core',
          version: '0.8.1',
          install_dir: '/runtime/worker-bin/0.8.1',
          provenance: {
            source: 'offline_import',
            trusted_by_stravia_minisign: true,
            archive_sha256: 'abc',
            imported_at_ms: 1700000000000,
          },
        }
      }
      if (cmd === 'open_desktop_worker_logs') return undefined
      return SAMPLE_STATE
    })

    expect(isDesktopWorkerAvailable()).toBe(true)
    expect(await getDesktopWorkerState()).toEqual(SAMPLE_STATE)
    await enableDesktopWorker()
    await disableDesktopWorker()
    await restartDesktopWorker()
    await checkDesktopWorkerCoreUpdate()
    await installDesktopWorkerCoreUpdate('force')
    await importDesktopWorkerOfflinePackage({
      package_kind: 'worker_core',
      archive_path: '/tmp/pkg.tar.gz',
      drain_mode: 'graceful',
    })
    await pickDesktopWorkerPath({ mode: 'file', title: 'Select archive' })
    await openDesktopWorkerLogs()

    expect(calls.map((c) => c.cmd)).toEqual([
      'get_desktop_worker_state',
      'enable_desktop_worker',
      'disable_desktop_worker',
      'restart_desktop_worker',
      'check_desktop_worker_core_update',
      'install_desktop_worker_core_update',
      'import_desktop_worker_offline_package',
      'pick_desktop_worker_path',
      'open_desktop_worker_logs',
    ])
    expect(calls[5]?.args).toEqual({ drainMode: 'force' })
    expect(calls[6]?.args).toEqual({
      request: { package_kind: 'worker_core', archive_path: '/tmp/pkg.tar.gz', drain_mode: 'graceful' },
    })
    expect(calls[7]?.args).toEqual({ options: { mode: 'file', title: 'Select archive' } })
  })

  test('subscribes to desktop-worker-state-changed and cleans up on unsubscribe', async () => {
    const tauri = installMockTauri(() => null)
    const received: DesktopWorkerState[] = []
    const unsub = subscribeDesktopWorkerState((state) => received.push(state))
    await Promise.resolve()
    await Promise.resolve()

    tauri.emit(DESKTOP_WORKER_STATE_CHANGED_EVENT, SAMPLE_STATE)
    expect(received).toHaveLength(1)
    expect(received[0]?.process_state).toBe('running')

    unsub()
    tauri.emit(DESKTOP_WORKER_STATE_CHANGED_EVENT, { ...SAMPLE_STATE, process_state: 'stopped' })
    expect(received).toHaveLength(1)
  })

  test('parses structured DesktopWorkerError from objects, JSON strings, and code-prefixed strings', () => {
    expect(asDesktopWorkerError({ code: 'SIGNATURE_VERIFICATION_FAILED', message: 'bad sig' })).toEqual({
      code: 'SIGNATURE_VERIFICATION_FAILED',
      message: 'bad sig',
      blockers: undefined,
    })
    expect(asDesktopWorkerError('{"code":"OFFLINE_SIGNATURE_REQUIRED","message":"missing .minisig"}')).toEqual({
      code: 'OFFLINE_SIGNATURE_REQUIRED',
      message: 'missing .minisig',
      blockers: undefined,
    })
    expect(asDesktopWorkerError('WORKER_CORE_MISSING: Binary not found')).toEqual({
      code: 'WORKER_CORE_MISSING',
      message: 'Binary not found',
    })
  })

  test('computes progress percentage and detects exit code kinds', () => {
    expect(
      desktopWorkerProgressPercent({
        kind: 'core_download',
        stage: 'downloading',
        completed_bytes: 50,
        total_bytes: 200,
        message: null,
      }),
    ).toBe(25)
    expect(
      desktopWorkerProgressPercent({
        kind: 'core_download',
        stage: 'verifying',
        completed_bytes: 0,
        total_bytes: null,
        message: null,
      }),
    ).toBeNull()
    expect(detectLastExitKind('Sidecar exited with exit code 11 (revoked)')).toBe('revoked')
    expect(detectLastExitKind('Sidecar exited with exit code 2 (invalid config)')).toBe('config_error')
    expect(detectLastExitKind('Unexpected crash')).toBe('generic')
  })

  test('enforces CE zero-commercial-noise signal gating for macOS guidance', () => {
    expect(hasBrowserCapabilitySignal({ capabilities: [], components: [], extensionTabCount: 0 })).toBe(false)
    expect(hasBrowserCapabilitySignal({ capabilities: ['worker_iris'] })).toBe(true)
    expect(hasBrowserCapabilitySignal({ components: [{ component_id: 'iris-bundle' }] })).toBe(true)
    expect(hasBrowserCapabilitySignal({ extensionTabCount: 1 })).toBe(true)

    expect(isMacOsManagedSidecar({ deployment_mode: 'managed_sidecar', os: 'darwin' })).toBe(true)
    expect(isMacOsManagedSidecar({ deployment_mode: 'managed_sidecar', os: 'macos' })).toBe(true)
    expect(isMacOsManagedSidecar({ deployment_mode: 'managed_sidecar', os: 'linux' })).toBe(false)
    expect(isMacOsManagedSidecar({ deployment_mode: 'remote', os: 'darwin' })).toBe(false)
  })
})
