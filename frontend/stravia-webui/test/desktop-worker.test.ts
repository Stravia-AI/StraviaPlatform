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
  isDesktopWorkerReferenceConflict,
  isDesktopWorkerStoppedForPurge,
  isMacOsManagedSidecar,
  migrateDesktopWorkerRuntimeRoot,
  openDesktopWorkerLogs,
  pickDesktopWorkerPath,
  purgeDesktopWorkerStorage,
  restartDesktopWorker,
  shouldShowIrisStorageTier,
  subscribeDesktopWorkerState,
  totalDiskUsageBytes,
  type DesktopWorkerState,
} from '../src/lib/desktop-worker.js'
import { desktopOperationStageLabel, formatDesktopWorkerError } from '../src/lib/desktop-worker-presentation.js'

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

  test('invokes runtime root migration and tiered storage purge with snake_case IPC args', async () => {
    const calls: Array<{ cmd: string; args?: Record<string, unknown> }> = []
    installMockTauri((cmd, args) => {
      calls.push({ cmd, args })
      if (cmd === 'migrate_desktop_worker_runtime_root') {
        const targetPath = typeof args?.target_path === 'string' ? args.target_path : SAMPLE_STATE.runtime_root
        return { ...SAMPLE_STATE, runtime_root: targetPath }
      }
      if (cmd === 'purge_desktop_worker_storage') {
        return { ...SAMPLE_STATE, disk_usage_breakdown: { ...SAMPLE_STATE.disk_usage_breakdown, models: 0 } }
      }
      return SAMPLE_STATE
    })

    const migrated = await migrateDesktopWorkerRuntimeRoot('/mnt/nvme/stravia-worker')
    expect(migrated.runtime_root).toBe('/mnt/nvme/stravia-worker')

    const purged = await purgeDesktopWorkerStorage(['models', 'engine_audio'], true)
    expect(purged.disk_usage_breakdown.models).toBe(0)

    expect(calls).toEqual([
      { cmd: 'migrate_desktop_worker_runtime_root', args: { target_path: '/mnt/nvme/stravia-worker' } },
      {
        cmd: 'purge_desktop_worker_storage',
        args: { scopes: ['models', 'engine_audio'], force_with_references: true },
      },
    ])
  })

  test('computes storage helpers, CE iris tier gating, purge stop guard, and reference conflict detection', () => {
    expect(
      totalDiskUsageBytes({ worker_core: 100, engine_audio: 200, iris_bundle: 0, models: 300, worker_state: 50 }),
    ).toBe(650)

    expect(
      shouldShowIrisStorageTier({
        hasBrowserCapability: false,
        breakdown: { worker_core: 100, engine_audio: 0, iris_bundle: 0, models: 0, worker_state: 0 },
      }),
    ).toBe(false)
    expect(
      shouldShowIrisStorageTier({
        hasBrowserCapability: true,
        breakdown: { worker_core: 100, engine_audio: 0, iris_bundle: 0, models: 0, worker_state: 0 },
      }),
    ).toBe(true)
    expect(
      shouldShowIrisStorageTier({
        hasBrowserCapability: false,
        breakdown: { worker_core: 100, engine_audio: 0, iris_bundle: 128, models: 0, worker_state: 0 },
      }),
    ).toBe(true)

    expect(isDesktopWorkerStoppedForPurge({ ...SAMPLE_STATE, enabled: false, process_state: 'stopped' })).toBe(true)
    expect(isDesktopWorkerStoppedForPurge({ ...SAMPLE_STATE, enabled: true, process_state: 'running' })).toBe(false)
    expect(isDesktopWorkerStoppedForPurge({ ...SAMPLE_STATE, enabled: true, process_state: 'stopped' })).toBe(false)
    expect(isDesktopWorkerStoppedForPurge({ ...SAMPLE_STATE, enabled: false, process_state: 'draining' })).toBe(false)

    const conflict = isDesktopWorkerReferenceConflict({
      code: 'RESOURCE_IN_USE',
      message: 'Referenced by enabled routes',
      blockers: [{ kind: 'model_backend', id: 'mb_1', label: 'tts-route' }],
    })
    expect(conflict?.code).toBe('RESOURCE_IN_USE')
    expect(conflict?.blockers).toHaveLength(1)
    expect(
      isDesktopWorkerReferenceConflict({ code: 'INSUFFICIENT_DISK_SPACE', message: 'not enough space' }),
    ).toBeNull()
  })

  test('formats Ticket 04 migration and purge error codes in en-US and zh-CN with raw diagnostic detail', () => {
    const codes = [
      'INVALID_MIGRATION_TARGET',
      'MIGRATION_IN_PROGRESS',
      'INSUFFICIENT_DISK_SPACE',
      'MIGRATION_FAILED',
      'WORKER_MUST_BE_STOPPED',
      'INVALID_PURGE_SCOPE',
      'RESOURCE_IN_USE',
      'PURGE_FAILED',
    ] as const

    for (const code of codes) {
      const en = formatDesktopWorkerError({ code, message: `raw detail for ${code}` }, 'en-US')
      const zh = formatDesktopWorkerError({ code, message: `raw detail for ${code}` }, 'zh-CN')
      expect(en.code).toBe(code)
      expect(en.message).not.toBe(`raw detail for ${code}`)
      expect(en.rawDetail).toBe(`raw detail for ${code}`)
      expect(zh.code).toBe(code)
      expect(zh.message).not.toBe(`raw detail for ${code}`)
      expect(zh.message).not.toBe(en.message)
      expect(zh.rawDetail).toBe(`raw detail for ${code}`)
    }
  })

  test('unknown desktop errors use localized summaries and only safe details', () => {
    const error = { code: 'FUTURE_CODE', message: 'check disk format' }
    expect(formatDesktopWorkerError(error, 'en-US')).toEqual({
      code: error.code,
      message: 'Request failed',
      rawDetail: error.message,
    })
    expect(formatDesktopWorkerError({ ...error, message: 'Authorization: private-diagnostic' }, 'zh-CN')).toEqual({
      code: error.code,
      message: '请求失败',
      rawDetail: error.code,
    })
    expect(
      formatDesktopWorkerError(Object.assign(new Error('private response'), { status: 503 }), 'en-US').rawDetail,
    ).toBe('HTTP 503')
  })

  test('resolves migration-specific operation progress stage labels in en-US and zh-CN', () => {
    expect(desktopOperationStageLabel('preparing', 'en-US', 'migration')).toContain('Stopping the local component')
    expect(desktopOperationStageLabel('copying', 'en-US', 'migration')).toContain('Copying')
    expect(desktopOperationStageLabel('verifying', 'en-US', 'migration')).toContain('SHA-256')
    expect(desktopOperationStageLabel('renamed', 'en-US', 'migration')).toContain('Switching')
    expect(desktopOperationStageLabel('verifying', 'zh-CN', 'migration')).toContain('SHA-256')
    expect(desktopOperationStageLabel('preparing', 'zh-CN', 'migration')).toContain('停止本地组件')
  })

  test('resolves core update draining and verifying_health stage labels in en-US and zh-CN', () => {
    const enFallback = desktopOperationStageLabel('unknown_stage', 'en-US', 'core_update')
    const zhFallback = desktopOperationStageLabel('unknown_stage', 'zh-CN', 'core_update')

    const enDraining = desktopOperationStageLabel('draining', 'en-US', 'core_update')
    const zhDraining = desktopOperationStageLabel('draining', 'zh-CN', 'core_update')
    const enHealth = desktopOperationStageLabel('verifying_health', 'en-US', 'core_update')
    const zhHealth = desktopOperationStageLabel('verifying_health', 'zh-CN', 'core_update')

    expect(enDraining).not.toBe(enFallback)
    expect(zhDraining).not.toBe(zhFallback)
    expect(enDraining).not.toBe(zhDraining)
    expect(enDraining).toContain('Waiting for active tasks')
    expect(zhDraining).toContain('等待当前任务完成')

    expect(enHealth).not.toBe(enFallback)
    expect(zhHealth).not.toBe(zhFallback)
    expect(enHealth).not.toBe(zhHealth)
    expect(enHealth).toContain('health')
    expect(zhHealth).toContain('健康')
  })
})
