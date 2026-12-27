import { invoke } from '@tauri-apps/api/core'
import { emitTo, listen } from '@tauri-apps/api/event'
import * as m from '#lib/paraglide/messages.js'
import type { StartupProgress } from '#lib/startup-progress.js'

export type DesktopStartupStatus = 'starting' | 'ready' | 'failed'
export type DesktopStartupStage = 'data_directory' | 'database_upgrade' | 'gateway' | 'session' | 'http' | 'desktop'
export type DesktopStartupWarningCode = 'autostart' | 'tray' | 'icons' | 'diagnostics'

export interface DesktopStartupIssue {
  code: string
  details: string
  reportPath?: string
}

export interface DesktopStartupWarning extends DesktopStartupIssue {
  code: DesktopStartupWarningCode
}

export interface DesktopStartupState {
  status: DesktopStartupStatus
  stage: DesktopStartupStage
  progress: StartupProgress | null
  error: DesktopStartupIssue | null
  warnings: DesktopStartupWarning[]
  logPath: string | null
  previousFailure: boolean
}

export const initialDesktopStartupState: DesktopStartupState = {
  status: 'starting',
  stage: 'desktop',
  progress: null,
  error: null,
  warnings: [],
  logPath: null,
  previousFailure: false,
}

export function desktopFrontendFailure(stage: DesktopStartupStage, details: string): DesktopStartupState {
  return {
    status: 'failed',
    stage,
    progress: null,
    error: { code: stage, details },
    warnings: [],
    logPath: null,
    previousFailure: false,
  }
}

function invokeDesktop<T>(command: string): Promise<T> {
  return invoke<T>(command)
}

export async function connectDesktopStartup(onState: (state: DesktopStartupState) => void): Promise<() => void> {
  let eventVersion = 0
  const unlisten = await listen<DesktopStartupState>('desktop-startup-changed', (event) => {
    eventVersion += 1
    onState(event.payload)
  })

  try {
    const versionBeforeSnapshot = eventVersion
    const snapshot = await invokeDesktop<DesktopStartupState>('get_desktop_startup_state')
    if (eventVersion === versionBeforeSnapshot) onState(snapshot)
    return unlisten
  } catch (error) {
    unlisten()
    throw error
  }
}

export function listenForUpgradeClose(
  status: () => DesktopStartupStatus | 'exiting',
  confirm: () => Promise<void>,
  exit: () => void,
): Promise<() => void> {
  return listen(
    'desktop-upgrade-close-requested',
    () => {
      // 原生事件已确认升级进行中，首帧快照可能尚未抵达。桥接失败时不依赖弹窗接管。
      const current = status()
      if (current === 'exiting') return
      if (current !== 'starting') {
        exit()
        return
      }
      void confirm()
        .then(() => emitTo({ kind: 'Window', label: 'main' }, 'desktop-upgrade-close-handled'))
        .catch(() => console.warn('Could not acknowledge upgrade close request'))
    },
    { target: 'main' },
  )
}

export function upgradeGuidance(code?: string): string {
  switch (code) {
    case 'disk_space':
      return m.desktop_startup_upgrade_disk_space()
    case 'dirty_data':
      return m.desktop_startup_upgrade_dirty_data()
    case 'verify_failed':
      return m.desktop_startup_upgrade_verify_failed()
    case 'unsupported':
      return m.desktop_startup_upgrade_unsupported()
    case 'source_modified':
      return m.desktop_startup_upgrade_source_modified()
    case 'target_not_empty':
      return m.desktop_startup_upgrade_target_not_empty()
    case 'cancelled':
      return m.desktop_startup_upgrade_cancelled()
    case 'pg_sidecar':
      return m.desktop_startup_upgrade_pg_sidecar()
    case 'io':
      return m.desktop_startup_upgrade_io()
    default:
      return m.desktop_startup_upgrade_database()
  }
}

export function canExportMigrationReport(state: DesktopStartupState): boolean {
  return state.status === 'failed' && state.stage === 'database_upgrade' && !!state.error?.reportPath
}

export function exportMigrationReport(): Promise<string> {
  return invokeDesktop('export_migration_report')
}

export interface LegacyBackupNotice {
  backupFile: string
  sizeBytes: number
  verifiedAt: string
}

export function getLegacyBackupNotice(): Promise<LegacyBackupNotice | null> {
  return invokeDesktop('get_legacy_backup_notice')
}

export async function dismissLegacyBackupNotice(action: 'later' | 'confirmed-delete'): Promise<void> {
  if (action === 'confirmed-delete') await invoke('delete_legacy_backup', { confirmed: true })
}

export function restartDesktop(): Promise<void> {
  return invokeDesktop('restart_desktop')
}

export function exitDesktop(): Promise<void> {
  return invokeDesktop('exit_desktop')
}

export function openDesktopLogs(): Promise<void> {
  return invokeDesktop('open_desktop_logs')
}
