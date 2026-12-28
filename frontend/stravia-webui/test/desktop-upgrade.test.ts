import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks'
import {
  canExportMigrationReport,
  dismissLegacyBackupNotice,
  exportMigrationReport,
  getLegacyBackupNotice,
  initialDesktopStartupState,
  desktopFrontendFailure,
  listenForUpgradeClose,
  upgradeGuidance,
  type DesktopStartupState,
} from '../src/lib/desktop-startup'
import { getLocale, overwriteGetLocale } from '../src/lib/paraglide/runtime.js'
import { startupPhaseLabel } from '../src/lib/startup-progress'

const phases = {
  upgrade_preflight: '正在检查旧版数据和可用空间',
  upgrade_copy_backup: '正在创建安全备份',
  upgrade_sqlite_schema: '正在整理旧版数据的副本',
  upgrade_pg_init: '正在准备新版数据库',
  upgrade_fts_export: '正在整理可搜索的历史记录',
  upgrade_load: '正在读取旧版数据',
  upgrade_index: '正在构建索引',
  upgrade_validate_fk: '正在检查记录之间的关联',
  upgrade_analyze: '正在优化新版数据库',
  upgrade_import: '正在导入旧版数据',
  upgrade_verify: '正在核对导入的数据',
  upgrade_cutover: '正在切换到新版数据库',
}

const issues = {
  disk_space: '腾出空间',
  dirty_data: '修复',
  verify_failed: '不一致',
  unsupported: '最新版',
  source_modified: '发生了变化',
  target_not_empty: '避免覆盖',
  cancelled: '自动重新升级',
  pg_sidecar: '重新安装',
  io: '文件夹权限',
  database: '重启应用',
}

describe('Desktop data upgrade', () => {
  test('localizes every phase and failure without exposing backend terms', () => {
    const original = getLocale
    try {
      for (const locale of ['zh-CN', 'en-US'] as const) {
        overwriteGetLocale(() => locale)
        const labels: string[] = []
        for (const [phase, expected] of Object.entries(phases)) {
          const label = startupPhaseLabel({ phase, label: 'backend', completed: 1, total: 2 })
          if (locale === 'zh-CN') expect(label).toBe(expected)
          labels.push(label)
        }
        for (const [code, expected] of Object.entries(issues)) {
          const label = upgradeGuidance(code)
          if (locale === 'zh-CN') expect(label).toContain(expected)
          labels.push(label)
        }
        expect(new Set(labels).size).toBe(labels.length)
        expect(labels.join(' ')).not.toMatch(/backend|SQLite|PostgreSQL|\bPG\d*\b|\bWAL\b|SHA-256|UUID|checkpoint/i)
      }
    } finally {
      overwriteGetLocale(original)
    }
  })

  test('offers export only for an upgrade failure with a report', () => {
    const state: DesktopStartupState = { ...initialDesktopStartupState, stage: 'database_upgrade', status: 'failed' }
    const error = { code: 'dirty_data', details: '' }
    expect(canExportMigrationReport({ ...state, error })).toBe(false)
    state.error = { ...error, reportPath: '/private/report.json' }
    expect(canExportMigrationReport(state)).toBe(true)
    expect(canExportMigrationReport({ ...state, stage: 'gateway' })).toBe(false)
    expect(canExportMigrationReport({ ...state, status: 'starting' })).toBe(false)
  })
})

describe('Desktop upgrade IPC', () => {
  const original = globalThis.window
  beforeEach(() => {
    Object.defineProperty(globalThis, 'window', { configurable: true, value: { crypto: globalThis.crypto } })
  })
  afterEach(() => {
    clearMocks()
    if (original) Object.defineProperty(globalThis, 'window', { configurable: true, value: original })
    else Reflect.deleteProperty(globalThis, 'window')
  })

  test('does not acknowledge a failed listener registration', async () => {
    const calls: string[] = []
    mockIPC((command) => {
      calls.push(command)
      throw new Error('listener unavailable')
    })
    const result = await listenForUpgradeClose(
      () => 'starting',
      () => Promise.resolve(),
      () => calls.push('exit'),
    ).catch((error: unknown) => error)
    expect(result).toEqual(new Error('listener unavailable'))
    expect(calls).toEqual(['plugin:event|listen'])
  })

  test.each([
    ['exit in progress', { status: 'exiting' }],
    ['before snapshot', initialDesktopStartupState],
    ['upgrading', { ...initialDesktopStartupState, stage: 'database_upgrade' }],
    ['upgrade failed', desktopFrontendFailure('database_upgrade', 'failure')],
    ['bridge failed', desktopFrontendFailure('desktop', 'frontend_startup_bridge_failed')],
  ] as const)('handles native close %s', async (_, state) => {
    let id = -1
    const calls: string[] = []
    mockIPC((command, args) => {
      if (command === 'plugin:event|listen') {
        const request = args as { handler: number; target: unknown; event: string }
        expect(request.target).toEqual({ kind: 'AnyLabel', label: 'main' })
        expect(request.event).toBe('desktop-upgrade-close-requested')
        id = request.handler
        return id
      }
      if (command === 'plugin:event|emit_to') {
        expect(args).toMatchObject({
          target: { kind: 'Window', label: 'main' },
          event: 'desktop-upgrade-close-handled',
        })
        calls.push('receipt')
      }
    })
    const stop = await listenForUpgradeClose(
      () => state.status,
      () => {
        calls.push('dialog')
        return Promise.resolve()
      },
      () => calls.push('exit'),
    )
    const host = window as unknown as { __TAURI_INTERNALS__: { runCallback(id: number, data: unknown): void } }
    host.__TAURI_INTERNALS__.runCallback(id, {})
    await Promise.resolve()
    expect(calls).toEqual(
      state.status === 'starting' ? ['dialog', 'receipt'] : state.status === 'exiting' ? [] : ['exit'],
    )
    stop()
  })

  test('exports without a path and only sends confirmation on explicit deletion', async () => {
    const calls: unknown[] = []
    const notice = { backupFile: 'stravia.db.v1.bak', sizeBytes: 1024, verifiedAt: '2026-01-01T00:00:00Z' }
    mockIPC((command, args) => {
      calls.push([command, args])
      if (command === 'get_legacy_backup_notice') return notice
      if (command === 'export_migration_report') return '{"ok":false}'
    })
    expect(await exportMigrationReport()).toBe('{"ok":false}')
    expect(await getLegacyBackupNotice()).toEqual(notice)
    await dismissLegacyBackupNotice('later')
    expect(calls).toEqual([
      ['export_migration_report', {}],
      ['get_legacy_backup_notice', {}],
    ])
    await dismissLegacyBackupNotice('confirmed-delete')
    expect(calls[2]).toEqual(['delete_legacy_backup', { confirmed: true }])
  })
})
