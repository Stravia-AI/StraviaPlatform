import { localizeBackendErrorMessage } from './backend-error.js'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'

export type UpdateChannel = 'release' | 'beta'
export type UpdateCheckStatus = 'idle' | 'up-to-date' | 'available' | 'error'
export type ProductUpdatePhase =
  'idle' | 'checking' | 'up-to-date' | 'available' | 'downloading' | 'downloaded' | 'installing' | 'error'

export interface AvailableUpdate {
  version: string
  published_at: string
  release_url: string
  manifest_url: string
  download_available: boolean
  download_error: string | null
}

export interface UpdateFailure {
  code: string
  message: string
  attempted_at: string
}

export interface UpdateStatus {
  revision: number
  current_version: string
  channel: UpdateChannel
  check_status: UpdateCheckStatus
  last_success_at: string | null
  last_failure: UpdateFailure | null
  available_update: AvailableUpdate | null
  skipped: boolean
  download_supported: boolean
}

export interface ReleaseNotesEntry {
  version: string
  tag_name: string
  prerelease: boolean
  published_at: string
  release_url: string
  format: string
  default_locale: string
  locales: Record<string, string>
}

export interface UpdateReleaseNotes {
  current_version: string
  target_version: string | null
  channel: UpdateChannel
  entries: ReleaseNotesEntry[]
}

export interface LocalizedReleaseNotes {
  locale: string
  fallback: boolean
  markdown: string
}

export interface ReleaseNotesDialogTarget {
  version: string
  releaseUrl: string | null
}

export interface DesktopUpdateSnapshot {
  phase: 'idle' | 'downloading' | 'downloaded' | 'installing' | 'error'
  target_version: string | null
  downloaded_bytes: number
  total_bytes: number | null
  error: string | null
}

export interface DesktopUpdateProgress {
  target_version: string
  downloaded_bytes: number
  total_bytes: number | null
  finished: boolean
}

export interface UpdateApi {
  get(signal?: AbortSignal): Promise<UpdateStatus>
  check(mode: 'automatic' | 'manual', revision: number): Promise<UpdateStatus>
  setChannel(channel: UpdateChannel, revision: number): Promise<UpdateStatus>
  skip(version: string | null, revision: number): Promise<UpdateStatus>
  notes?(version?: string): Promise<UpdateReleaseNotes>
}

export interface DesktopUpdateBridge {
  snapshot(): Promise<DesktopUpdateSnapshot>
  download(version: string): Promise<DesktopUpdateSnapshot>
  install(): Promise<void>
  onProgress(listener: (progress: DesktopUpdateProgress) => void): Promise<() => void>
  onState?(listener: (snapshot: DesktopUpdateSnapshot) => void): Promise<() => void>
}

export interface ProductUpdateViewState {
  phase: ProductUpdatePhase
  targetVersion: string | null
  downloadedBytes: number
  totalBytes: number | null
  error: string | null
  installPromptOpen: boolean
  downloadedReleaseUrl: string | null
}

export interface ProductUpdateCoordinatorSnapshot {
  status: UpdateStatus | null
  state: ProductUpdateViewState
  notification: AvailableUpdate | null
  notesDialog: ReleaseNotesDialogTarget | null
}

type SnapshotListener = (snapshot: ProductUpdateCoordinatorSnapshot) => void

const initialViewState: ProductUpdateViewState = {
  phase: 'idle',
  targetVersion: null,
  downloadedBytes: 0,
  totalBytes: null,
  error: null,
  installPromptOpen: false,
  downloadedReleaseUrl: null,
}

export function supportsInAppInstallProgress(userAgent: string): boolean {
  return !userAgent.includes('Windows')
}

export function isPrereleaseVersion(version: string): boolean {
  const withoutBuild = version.split('+', 1)[0] ?? ''
  return withoutBuild.includes('-')
}

export function formatVersionLabel(version: string): string {
  const trimmed = version.trim()
  if (!trimmed) return ''
  return trimmed.startsWith('v') || trimmed.startsWith('V') ? trimmed : `v${trimmed}`
}

export function selectReleaseNotesLocale(entry: ReleaseNotesEntry, uiLocale: string): LocalizedReleaseNotes {
  const normalized = uiLocale.toLowerCase().startsWith('zh') ? 'zh-CN' : 'en'
  const exact = entry.locales[normalized]
  if (exact && exact.trim().length > 0) {
    return { locale: normalized, fallback: false, markdown: exact }
  }
  const fallbackDefault = entry.locales[entry.default_locale]
  if (fallbackDefault && fallbackDefault.trim().length > 0) {
    return { locale: entry.default_locale, fallback: true, markdown: fallbackDefault }
  }
  const firstAvailable = Object.entries(entry.locales).find(([, value]) => value.trim().length > 0)
  if (firstAvailable) {
    return { locale: firstAvailable[0], fallback: true, markdown: firstAvailable[1] }
  }
  return { locale: normalized, fallback: true, markdown: '' }
}

export class ProductUpdateController {
  status: UpdateStatus | null = null
  state: ProductUpdateViewState = initialViewState
  notification: AvailableUpdate | null = null
  notesDialog: ReleaseNotesDialogTarget | null = null

  readonly #api: UpdateApi
  readonly #desktop: DesktopUpdateBridge | null
  readonly #listener: SnapshotListener
  readonly #notifiedVersions = new Set<string>()
  #automaticStarted = false
  #loadSucceeded: boolean | undefined
  #loadInFlight: Promise<void> | null = null
  #checkInFlight: Promise<UpdateStatus> | null = null
  #stateEpoch = 0

  constructor(
    api: UpdateApi,
    desktop: DesktopUpdateBridge | null = null,
    listener: SnapshotListener = () => undefined,
  ) {
    this.#api = api
    this.#desktop = desktop
    this.#listener = listener
  }

  async load(signal?: AbortSignal): Promise<void> {
    if (this.#loadInFlight) return this.#loadInFlight
    // 桌面恢复会覆盖界面状态，不能据此推断本次初始读取成功。
    this.#loadSucceeded = false
    const task = this.executeLoad(this.#stateEpoch, signal)
    this.#loadInFlight = task
    try {
      await task
    } finally {
      if (this.#loadInFlight === task) {
        this.#loadInFlight = null
      }
    }
  }

  private async executeLoad(epoch: number, signal?: AbortSignal): Promise<void> {
    try {
      const status = await this.#api.get(signal)
      if (epoch !== this.#stateEpoch || signal?.aborted) return
      this.#loadSucceeded = true
      this.#needsVerification = false
      if (this.#checkInFlight) {
        if (!this.status) {
          this.status = status
          this.publish()
        }
        return
      }
      this.applyStatus(status)
    } catch (error) {
      if (signal?.aborted) return
      if (
        epoch === this.#stateEpoch &&
        !this.#checkInFlight &&
        !['downloading', 'downloaded', 'installing'].includes(this.state.phase)
      ) {
        this.state = { ...initialViewState, phase: 'error', error: localizeBackendErrorMessage(error) }
        this.publish()
      }
    }
  }

  async automaticCheck(): Promise<void> {
    if (this.#automaticStarted || this.#loadSucceeded === false) return
    this.#automaticStarted = true
    try {
      const status = await this.check('automatic')
      const available = status.available_update
      if (
        status.check_status === 'available' &&
        available &&
        !status.skipped &&
        !this.#notifiedVersions.has(available.version)
      ) {
        this.#notifiedVersions.add(available.version)
        this.notification = available
        this.publish()
      }
    } catch {
      // Automatic checks are deliberately silent; Settings retains the failure state.
    }
  }

  async manualCheck(): Promise<UpdateCheckStatus> {
    try {
      return (await this.check('manual')).check_status
    } catch (error) {
      this.state = { ...this.state, phase: 'error', error: localizeBackendErrorMessage(error) }
      this.publish()
      return 'error'
    }
  }

  async silentCheck(): Promise<UpdateCheckStatus | null> {
    if (this.status?.last_failure?.code === 'UPDATE_CHECK_DISABLED') return null
    try {
      return (await this.check('automatic')).check_status
    } catch {
      return null
    }
  }

  async setChannel(channel: UpdateChannel): Promise<UpdateStatus> {
    if (['downloading', 'installing'].includes(this.state.phase)) {
      if (this.status) return this.status
      throw new Error('Cannot change update channel while an update is in progress')
    }
    const status = await this.update((revision) => this.#api.setChannel(channel, revision))
    this.#stateEpoch += 1
    this.#loadInFlight = null
    this.#checkInFlight = null
    this.notification = null
    if (
      this.state.phase === 'downloaded' &&
      this.state.targetVersion &&
      channel === 'release' &&
      isPrereleaseVersion(this.state.targetVersion)
    ) {
      this.state = { ...initialViewState }
    }
    this.applyStatus(status)
    return status
  }

  async skipAvailableVersion(): Promise<void> {
    const version = this.status?.available_update?.version
    if (!version) return
    this.applyStatus(await this.update((revision) => this.#api.skip(version, revision)))
    this.notification = null
    this.publish()
  }

  async clearSkippedVersion(): Promise<void> {
    this.applyStatus(await this.update((revision) => this.#api.skip(null, revision)))
  }

  dismissNotification(): void {
    this.notification = null
    this.publish()
  }

  async connectDesktopBridge(): Promise<() => void> {
    if (!this.#desktop) return () => undefined
    const unlistenProgress = await this.#desktop.onProgress((progress) => {
      if (this.state.phase !== 'downloading' || this.state.targetVersion !== progress.target_version) return
      this.state = { ...this.state, downloadedBytes: progress.downloaded_bytes, totalBytes: progress.total_bytes }
      this.publish()
    })
    let unlistenState: (() => void) | null = null
    if (this.#desktop.onState) {
      try {
        unlistenState = await this.#desktop.onState((snapshot) => {
          this.applyDesktopSnapshot(snapshot)
        })
      } catch (error) {
        unlistenProgress()
        throw error
      }
    }
    try {
      this.applyDesktopSnapshot(await this.#desktop.snapshot())
    } catch (error) {
      unlistenState?.()
      unlistenProgress()
      throw error
    }
    return () => {
      unlistenState?.()
      unlistenProgress()
    }
  }

  async downloadAvailableUpdate(): Promise<void> {
    const update = this.status?.available_update
    if (!this.#desktop || !update || !this.status?.download_supported || !update.download_available) return
    this.notification = null
    this.state = {
      phase: 'downloading',
      targetVersion: update.version,
      downloadedBytes: 0,
      totalBytes: null,
      error: null,
      installPromptOpen: false,
      downloadedReleaseUrl: update.release_url,
    }
    this.publish()
    try {
      this.applyDesktopSnapshot(await this.#desktop.download(update.version))
    } catch (error) {
      this.state = { ...this.state, phase: 'error', error: localizeBackendErrorMessage(error) }
      this.publish()
    }
  }

  async installDownloadedUpdate(): Promise<void> {
    if (!this.#desktop || this.state.phase !== 'downloaded') return
    this.state = { ...this.state, phase: 'installing', error: null, installPromptOpen: false }
    this.publish()
    try {
      await this.#desktop.install()
    } catch (error) {
      this.state = { ...this.state, phase: 'downloaded', error: errorMessage(error) }
      this.publish()
    }
  }

  requestInstallPrompt(): void {
    if (this.state.phase !== 'downloaded') return
    this.state = { ...this.state, installPromptOpen: true }
    this.publish()
  }

  dismissInstallPrompt(): void {
    if (!this.state.installPromptOpen) return
    this.state = { ...this.state, installPromptOpen: false }
    this.publish()
  }

  openNotesDialog(version: string, releaseUrl: string | null = null): void {
    this.notesDialog = { version, releaseUrl }
    this.publish()
  }

  closeNotesDialog(): void {
    if (!this.notesDialog) return
    this.notesDialog = null
    this.publish()
  }

  #needsVerification = false
  #verification: Promise<void> | null = null
  private async update(action: (revision: number) => Promise<UpdateStatus>) {
    if (this.#verification) throw new Error('Updates refresh required')
    if (this.#needsVerification) {
      await this.load()
      if (this.#needsVerification) throw new Error('Updates refresh required')
    }
    const revision = this.status?.revision ?? (await this.#api.get()).revision
    try {
      return await action(revision)
    } catch (error) {
      if (!(
        error &&
        typeof error === 'object' &&
        'commit_state' in error &&
        error.commit_state === 'none' &&
        (!('status' in error) || error.status !== 409)
      )) {
        this.#needsVerification = true
        this.#stateEpoch += 1
        this.#loadInFlight = null
        this.#checkInFlight = null
        this.#verification = this.load().finally(() => {
          this.#verification = null
        })
      }
      throw error
    }
  }
  private async check(mode: 'automatic' | 'manual'): Promise<UpdateStatus> {
    if (this.#checkInFlight) return this.#checkInFlight
    const epoch = this.#stateEpoch
    if (!['downloading', 'downloaded', 'installing'].includes(this.state.phase)) {
      this.state = { ...this.state, phase: 'checking', error: null }
      this.publish()
    }
    const request = this.update((revision) => this.#api.check(mode, revision))
    this.#checkInFlight = request
    try {
      const status = await request
      if (epoch === this.#stateEpoch) {
        this.applyStatus(status)
      }
      return this.status ?? status
    } catch (error) {
      if (epoch === this.#stateEpoch && this.state.phase === 'checking') {
        this.state = {
          ...initialViewState,
          phase: this.status?.check_status ?? 'idle',
          targetVersion: this.status?.available_update?.version ?? null,
        }
        this.publish()
      }
      throw error
    } finally {
      if (this.#checkInFlight === request) {
        this.#checkInFlight = null
      }
    }
  }

  private applyStatus(status: UpdateStatus): void {
    this.status = status
    if (this.notification) {
      if (!status.available_update || status.skipped) {
        this.notification = null
      } else if (this.notification.version !== status.available_update.version) {
        this.#notifiedVersions.add(status.available_update.version)
        this.notification = status.available_update
      }
    }
    if (!['downloading', 'downloaded', 'installing'].includes(this.state.phase)) {
      this.state = {
        ...initialViewState,
        phase: status.check_status,
        targetVersion: status.available_update?.version ?? null,
      }
    }
    this.publish()
  }

  private applyDesktopSnapshot(snapshot: DesktopUpdateSnapshot): void {
    if (snapshot.phase === 'idle') return
    const downloadedReleaseUrl =
      this.state.targetVersion === snapshot.target_version
        ? this.state.downloadedReleaseUrl
        : this.status?.available_update?.version === snapshot.target_version
          ? this.status.available_update.release_url
          : null
    this.state = {
      phase: snapshot.phase,
      targetVersion: snapshot.target_version,
      downloadedBytes: snapshot.downloaded_bytes,
      totalBytes: snapshot.total_bytes,
      error: snapshot.error,
      installPromptOpen: snapshot.phase === 'downloaded',
      downloadedReleaseUrl,
    }
    this.publish()
  }

  private publish(): void {
    this.#listener({
      status: this.status,
      state: this.state,
      notification: this.notification,
      notesDialog: this.notesDialog,
    })
  }
}

export function createDesktopUpdateBridge(): DesktopUpdateBridge {
  return {
    snapshot: () => invoke<DesktopUpdateSnapshot>('get_desktop_update_state'),
    download: (version) => invoke<DesktopUpdateSnapshot>('download_product_update', { version }),
    install: async () => {
      await invoke<void>('install_product_update')
    },
    onProgress: (listener) =>
      listen<DesktopUpdateProgress>('stravia://product-update-progress', (event) => listener(event.payload)),
    onState: (listener) =>
      listen<DesktopUpdateSnapshot>('stravia://product-update-state', (event) => listener(event.payload)),
  }
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}
