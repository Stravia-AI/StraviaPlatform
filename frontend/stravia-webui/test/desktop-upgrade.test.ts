import { describe, expect, test } from 'bun:test'
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks'
import {
  canExportMigrationReport,
  dismissLegacyBackupNotice,
  exportMigrationReport,
  getLegacyBackupNotice,
  initialDesktopStartupState,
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
        expect(new Set(labels).size).toBe(17)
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

  test('exports without a path and only sends confirmation on explicit deletion', async () => {
    const original = globalThis.window
    const calls: unknown[] = []
    const notice = { backupFile: 'stravia.db.v1.bak', sizeBytes: 1024, verifiedAt: '2026-01-01T00:00:00Z' }
    Object.defineProperty(globalThis, 'window', { configurable: true, value: {} })
    try {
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
    } finally {
      clearMocks()
      if (original) Object.defineProperty(globalThis, 'window', { configurable: true, value: original })
      else Reflect.deleteProperty(globalThis, 'window')
    }
  })
})
