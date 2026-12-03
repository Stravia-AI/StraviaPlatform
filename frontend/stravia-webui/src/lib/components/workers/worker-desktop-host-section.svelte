<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { useQueryClient } from '@tanstack/svelte-query'
import ArrowRightIcon from '@lucide/svelte/icons/arrow-right'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import DownloadIcon from '@lucide/svelte/icons/download'
import FileTextIcon from '@lucide/svelte/icons/file-text'
import FolderOpenIcon from '@lucide/svelte/icons/folder-open'
import PackagePlusIcon from '@lucide/svelte/icons/package-plus'
import PlayIcon from '@lucide/svelte/icons/play'
import PowerIcon from '@lucide/svelte/icons/power'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import RotateCwIcon from '@lucide/svelte/icons/rotate-cw'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import {
  DESKTOP_WORKER_STATE_QUERY_KEY,
  checkDesktopWorkerCoreUpdate,
  desktopWorkerProgressPercent,
  detectLastExitKind,
  disableDesktopWorker,
  enableDesktopWorker,
  importDesktopWorkerOfflinePackage,
  installDesktopWorkerCoreUpdate,
  isDesktopSidecarOperationActive,
  isDesktopWorkerAvailable,
  openDesktopWorkerLogs,
  pickDesktopWorkerPath,
  restartDesktopWorker,
  type CoreUpdateDrainMode,
  type DesktopWorkerCoreInstallResult,
  type DesktopWorkerCoreUpdateCheck,
  type DesktopWorkerState,
  type OfflinePackageKind,
} from '#lib/desktop-worker.js'
import {
  desktopOperationStageLabel,
  formatDesktopWorkerError,
  localizeDesktopWorkerError,
  resolveDesktopProcessStatus,
  type DesktopWorkerErrorPresentation,
} from '#lib/desktop-worker-presentation.js'
import { formatBytes } from '#lib/format.js'
import type { WorkerDetailView } from '#lib/types/worker.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  worker: WorkerDetailView
  desktopState: DesktopWorkerState | null
  loading?: boolean
  error?: unknown
  onRetry?: () => void
  onStateChange?: (next: DesktopWorkerState) => void
  /** Optional CE-quota-aware enable handler from parent route. */
  onRequestEnable?: () => Promise<void>
  /** True only when EE / browser capability signals exist (strictly false in CE). */
  hasBrowserCapability?: boolean
  /** Incrementing signal from detail page header to open the core update install dialog. */
  updateSignal?: number
  /** Disables host lifecycle buttons while header-level host action is in flight. */
  busyExternal?: boolean
}

let {
  worker,
  desktopState,
  loading = false,
  error = null,
  onRetry,
  onStateChange,
  onRequestEnable,
  hasBrowserCapability = false,
  updateSignal = 0,
  busyExternal = false,
}: Props = $props()

const queryClient = useQueryClient()
const desktopAvailable = isDesktopWorkerAvailable()
const shouldRender = $derived(desktopAvailable && worker.deployment_mode === 'managed_sidecar')

const processStatus = $derived(desktopState ? resolveDesktopProcessStatus(desktopState.process_state) : null)
const operationProgress = $derived(
  desktopState && isDesktopSidecarOperationActive(desktopState.operation_progress)
    ? desktopState.operation_progress
    : null,
)
const operationActive = $derived(Boolean(operationProgress))
const operationPercent = $derived(desktopWorkerProgressPercent(operationProgress))
const operationStageText = $derived(operationProgress ? desktopOperationStageLabel(operationProgress.stage) : '')

const lastExitKind = $derived(detectLastExitKind(desktopState?.last_exit_error))
const showUpgradeRequiredAlert = $derived(desktopState?.process_state === 'upgrade_required')
const showExitAlert = $derived(
  Boolean(
    desktopState &&
    !showUpgradeRequiredAlert &&
    (desktopState.process_state === 'crashed_backoff_stopped' || Boolean(desktopState.last_exit_error)),
  ),
)

const activeTaskCount = $derived(Math.max(worker.active_task_ids.length, worker.telemetry?.active_tasks ?? 0))
const activeDownloadCount = $derived(Math.max(worker.active_downloads.length, worker.telemetry?.active_downloads ?? 0))
const totalActiveWork = $derived(activeTaskCount + activeDownloadCount)

const runtimeSettingsHref = `${resolve('/settings')}?view=data#worker-runtime`

// ── Host Lifecycle Actions ──

let hostAction = $state<'enable' | 'disable' | 'restart' | null>(null)
let openingLogs = $state(false)

async function applyDesktopState(next: DesktopWorkerState): Promise<void> {
  queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, next)
  onStateChange?.(next)
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
    queryClient.invalidateQueries({ queryKey: ['workers'] }),
  ])
}

async function handleEnable(): Promise<void> {
  if (hostAction || busyExternal || operationActive) return
  if (onRequestEnable) {
    await onRequestEnable()
    return
  }
  hostAction = 'enable'
  try {
    const next = await enableDesktopWorker()
    await applyDesktopState(next)
    toast.success(m.workers_desktop_enabled_toast())
  } catch (err) {
    toast.error(localizeDesktopWorkerError(err))
  } finally {
    hostAction = null
  }
}

async function handleDisable(): Promise<void> {
  if (hostAction || busyExternal || operationActive) return
  hostAction = 'disable'
  try {
    const next = await disableDesktopWorker()
    await applyDesktopState(next)
    toast.success(m.workers_desktop_disabled_toast())
  } catch (err) {
    toast.error(localizeDesktopWorkerError(err))
  } finally {
    hostAction = null
  }
}

async function handleRestart(): Promise<void> {
  if (hostAction || busyExternal || operationActive) return
  hostAction = 'restart'
  try {
    const next = await restartDesktopWorker()
    await applyDesktopState(next)
    toast.success(m.workers_desktop_restarted_toast())
  } catch (err) {
    toast.error(localizeDesktopWorkerError(err))
  } finally {
    hostAction = null
  }
}

async function handleOpenLogs(): Promise<void> {
  if (openingLogs) return
  openingLogs = true
  try {
    await openDesktopWorkerLogs()
  } catch (err) {
    toast.error(localizeDesktopWorkerError(err))
  } finally {
    openingLogs = false
  }
}

// ── Core Update Check & Install Dialog ──

let checkingUpdate = $state(false)
let updateCheck = $state<DesktopWorkerCoreUpdateCheck | null>(null)
let updateCheckError = $state<DesktopWorkerErrorPresentation | null>(null)

let installDialogOpen = $state(false)
let installDrainMode = $state<CoreUpdateDrainMode>('graceful')
let installingCore = $state(false)
let installError = $state<DesktopWorkerErrorPresentation | null>(null)
let lastRollback = $state<DesktopWorkerCoreInstallResult | null>(null)

let lastUpdateSignal = untrack(() => updateSignal)

$effect(() => {
  if (updateSignal > lastUpdateSignal) {
    lastUpdateSignal = updateSignal
    if (shouldRender) {
      openInstallDialog()
    }
  }
})

const drainModeOptions: SegmentedControlOption<CoreUpdateDrainMode>[] = $derived([
  { value: 'graceful', label: m.workers_desktop_install_drain_graceful() },
  { value: 'force', label: m.workers_desktop_install_drain_force() },
])

async function handleCheckUpdate(): Promise<void> {
  if (checkingUpdate || installingCore || operationActive) return
  checkingUpdate = true
  updateCheckError = null
  try {
    const result = await checkDesktopWorkerCoreUpdate()
    updateCheck = result
    if (result.update_available) {
      toast.success(m.workers_desktop_update_available_toast({ version: result.latest_version }))
    } else {
      toast.success(m.workers_desktop_update_up_to_date_toast())
    }
  } catch (err) {
    updateCheckError = formatDesktopWorkerError(err)
  } finally {
    checkingUpdate = false
  }
}

function openInstallDialog(): void {
  if (installingCore || operationActive) return
  installDrainMode = 'graceful'
  installError = null
  installDialogOpen = true
}

function handleInstallDialogOpenChange(nextOpen: boolean): void {
  if (installingCore) return
  installDialogOpen = nextOpen
  if (!nextOpen) installError = null
}

async function handleInstallCoreUpdate(): Promise<void> {
  if (installingCore) return
  installingCore = true
  installError = null
  try {
    const result = await installDesktopWorkerCoreUpdate(installDrainMode)
    await applyDesktopState(result.state)
    installDialogOpen = false
    if (result.rolled_back) {
      lastRollback = result
      toast.warning(
        m.workers_desktop_rollback_toast({
          version: result.previous_version ?? result.state.installed_core_version ?? '',
        }),
      )
    } else {
      lastRollback = null
      updateCheck = null
      toast.success(m.workers_desktop_core_updated_toast({ version: result.installed_version }))
    }
  } catch (err) {
    installError = formatDesktopWorkerError(err)
  } finally {
    installingCore = false
  }
}

// ── Offline Package Import Dialog ──

let offlineDialogOpen = $state(false)
let offlineKind = $state<OfflinePackageKind>('worker_core')
let offlineArchivePath = $state('')
let offlineSignaturePath = $state('')
let offlineVersion = $state('')
let offlineVariant = $state('auto')
let offlineDrainMode = $state<CoreUpdateDrainMode>('graceful')
let pickingOfflineField = $state<'archive' | 'signature' | null>(null)
let importingOffline = $state(false)
let offlineError = $state<DesktopWorkerErrorPresentation | null>(null)

const effectiveOfflineKind = $derived<OfflinePackageKind>(
  offlineKind === 'iris_bundle' && !hasBrowserCapability ? 'worker_core' : offlineKind,
)

const offlineKindOptions = $derived.by((): SegmentedControlOption<OfflinePackageKind>[] => {
  const options: SegmentedControlOption<OfflinePackageKind>[] = [
    { value: 'worker_core', label: m.workers_desktop_offline_kind_core() },
    { value: 'engine_audio', label: m.workers_desktop_offline_kind_audio() },
  ]
  if (hasBrowserCapability) {
    options.push({ value: 'iris_bundle', label: m.workers_desktop_offline_kind_iris() })
  }
  return options
})

const requiresMinisign = $derived(effectiveOfflineKind === 'worker_core' || effectiveOfflineKind === 'iris_bundle')

function resetOfflineForm(): void {
  offlineKind = 'worker_core'
  offlineArchivePath = ''
  offlineSignaturePath = ''
  offlineVersion = ''
  offlineVariant = 'auto'
  offlineDrainMode = 'graceful'
  offlineError = null
}

function openOfflineDialog(): void {
  if (importingOffline || operationActive) return
  resetOfflineForm()
  offlineDialogOpen = true
}

function handleOfflineDialogOpenChange(nextOpen: boolean): void {
  if (importingOffline || pickingOfflineField) return
  offlineDialogOpen = nextOpen
  if (!nextOpen) resetOfflineForm()
}

async function pickOfflineArchive(): Promise<void> {
  if (pickingOfflineField || importingOffline) return
  pickingOfflineField = 'archive'
  offlineError = null
  try {
    const selected = await pickDesktopWorkerPath({
      mode: 'file',
      title: m.workers_desktop_offline_pick_archive_title(),
      filters: [
        { name: m.workers_desktop_offline_archive_filter(), extensions: ['gz', 'tgz', 'zip', 'tar', 'xz', 'zst'] },
      ],
    })
    if (selected) offlineArchivePath = selected
  } catch (err) {
    offlineError = formatDesktopWorkerError(err)
  } finally {
    pickingOfflineField = null
  }
}

async function pickOfflineSignature(): Promise<void> {
  if (pickingOfflineField || importingOffline) return
  pickingOfflineField = 'signature'
  offlineError = null
  try {
    const selected = await pickDesktopWorkerPath({
      mode: 'file',
      title: m.workers_desktop_offline_pick_sig_title(),
      filters: [{ name: 'Minisign', extensions: ['minisig', 'sig'] }],
    })
    if (selected) offlineSignaturePath = selected
  } catch (err) {
    offlineError = formatDesktopWorkerError(err)
  } finally {
    pickingOfflineField = null
  }
}

async function handleImportOfflinePackage(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (importingOffline || pickingOfflineField) return
  const archive = offlineArchivePath.trim()
  if (!archive) {
    offlineError = { code: null, message: m.workers_desktop_offline_archive_required(), rawDetail: null }
    return
  }

  importingOffline = true
  offlineError = null
  try {
    const kind = effectiveOfflineKind
    const result = await importDesktopWorkerOfflinePackage({
      package_kind: kind,
      archive_path: archive,
      signature_path: requiresMinisign && offlineSignaturePath.trim() ? offlineSignaturePath.trim() : null,
      version: offlineVersion.trim() || null,
      variant: kind === 'engine_audio' && offlineVariant !== 'auto' ? offlineVariant : null,
      drain_mode: kind === 'worker_core' ? offlineDrainMode : undefined,
    })

    if (result.core_install?.state) {
      await applyDesktopState(result.core_install.state)
    } else {
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: DESKTOP_WORKER_STATE_QUERY_KEY }),
        queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
        queryClient.invalidateQueries({ queryKey: ['worker-components', worker.id] }),
        queryClient.invalidateQueries({ queryKey: ['workers'] }),
      ])
    }

    offlineDialogOpen = false
    if (result.core_install?.rolled_back) {
      lastRollback = result.core_install
      toast.warning(
        m.workers_desktop_rollback_toast({
          version: result.core_install.previous_version ?? result.core_install.state.installed_core_version ?? '',
        }),
      )
    } else {
      if (kind === 'worker_core') {
        lastRollback = null
        updateCheck = null
      }
      toast.success(m.workers_desktop_offline_import_success({ version: result.version }))
    }
    resetOfflineForm()
  } catch (err) {
    offlineError = formatDesktopWorkerError(err)
  } finally {
    importingOffline = false
  }
}
</script>

{#if shouldRender}
  <SettingsSection id="worker-desktop-host" title={m.workers_desktop_host_section()}>
    {#snippet action()}
      <Button type="button" variant="outline" size="sm" disabled={openingLogs} onclick={() => void handleOpenLogs()}>
        {#if openingLogs}
          <Spinner data-icon="inline-start" />
        {:else}
          <FileTextIcon data-icon="inline-start" />
        {/if}
        {m.workers_desktop_open_logs()}
      </Button>
    {/snippet}

    {#if loading && !desktopState}
      <div class="flex flex-col gap-2.5 p-4">
        <Skeleton class="h-9 w-full" />
        <Skeleton class="h-9 w-full" />
        <Skeleton class="h-9 w-full" />
      </div>
    {:else if error && !desktopState}
      <div class="p-4">
        <RequestFailure
          title={m.workers_desktop_host_load_failed()}
          message={localizeDesktopWorkerError(error)}
          retry={onRetry} />
      </div>
    {:else if desktopState}
      {@const isRunningOrActive = desktopState.enabled && desktopState.process_state !== 'stopped'}
      {@const controlsDisabled = Boolean(hostAction) || busyExternal || operationActive || installingCore}

      <!-- Actionable State Alerts & Active Operation Progress -->
      {#if showUpgradeRequiredAlert || showExitAlert || lastRollback || operationProgress}
        <div class="flex flex-col gap-3 border-b border-border/60 p-4">
          {#if showUpgradeRequiredAlert}
            <Alert.Root variant="warning" data-slot="desktop-worker-upgrade-required">
              <TriangleAlertIcon />
              <Alert.Title>{m.workers_desktop_upgrade_required_title()}</Alert.Title>
              <Alert.Description class="flex flex-col items-start gap-2.5">
                <span>{m.workers_desktop_upgrade_required_desc()}</span>
                {#if desktopState.last_exit_error}
                  <span class="font-technical text-xs text-muted-foreground [overflow-wrap:anywhere]">
                    {desktopState.last_exit_error}
                  </span>
                {/if}
                <div class="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    size="sm"
                    disabled={installingCore || operationActive}
                    onclick={openInstallDialog}>
                    <DownloadIcon data-icon="inline-start" />
                    {m.workers_desktop_update_core_action()}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={openingLogs}
                    onclick={() => void handleOpenLogs()}>
                    <FileTextIcon data-icon="inline-start" />
                    {m.workers_desktop_open_logs()}
                  </Button>
                </div>
              </Alert.Description>
            </Alert.Root>
          {/if}

          {#if showExitAlert}
            {@const isBackoffStopped = desktopState.process_state === 'crashed_backoff_stopped'}
            <Alert.Root variant="destructive" data-slot="desktop-worker-exit-alert">
              <TriangleAlertIcon />
              <Alert.Title>
                {#if isBackoffStopped}
                  {m.workers_desktop_crashed_backoff_title({
                    count: Math.max(desktopState.consecutive_crash_count, 5),
                  })}
                {:else if lastExitKind === 'revoked'}
                  {m.workers_desktop_exit_revoked_title()}
                {:else if lastExitKind === 'config_error'}
                  {m.workers_desktop_exit_config_title()}
                {:else}
                  {m.workers_desktop_exit_generic_title()}
                {/if}
              </Alert.Title>
              <Alert.Description class="flex flex-col items-start gap-2.5">
                {#if isBackoffStopped}
                  <span>{m.workers_desktop_crashed_backoff_desc()}</span>
                {:else if lastExitKind === 'revoked'}
                  <span>{m.workers_desktop_exit_revoked_desc()}</span>
                {:else if lastExitKind === 'config_error'}
                  <span>{m.workers_desktop_exit_config_desc()}</span>
                {/if}
                {#if desktopState.last_exit_error}
                  <span class="font-technical text-xs [overflow-wrap:anywhere]">{desktopState.last_exit_error}</span>
                {/if}
                <div class="flex flex-wrap items-center gap-2">
                  <Button type="button" size="sm" disabled={controlsDisabled} onclick={() => void handleRestart()}>
                    {#if hostAction === 'restart'}
                      <Spinner data-icon="inline-start" />
                    {:else}
                      <RotateCwIcon data-icon="inline-start" />
                    {/if}
                    {m.workers_desktop_restart_local()}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={openingLogs}
                    onclick={() => void handleOpenLogs()}>
                    <FileTextIcon data-icon="inline-start" />
                    {m.workers_desktop_open_logs()}
                  </Button>
                </div>
              </Alert.Description>
            </Alert.Root>
          {/if}

          {#if lastRollback}
            {@const rollbackTarget = lastRollback.previous_version ?? desktopState.installed_core_version ?? '—'}
            <Alert.Root variant="warning" data-slot="desktop-worker-rollback-alert">
              <TriangleAlertIcon />
              <Alert.Title>{m.workers_desktop_rollback_title({ version: rollbackTarget })}</Alert.Title>
              <Alert.Description class="flex flex-col items-start gap-2">
                <span>
                  {m.workers_desktop_rollback_desc({
                    target: lastRollback.installed_version,
                    previous: rollbackTarget,
                  })}
                </span>
                {#if lastRollback.rollback_reason}
                  <span class="font-technical text-xs text-muted-foreground [overflow-wrap:anywhere]">
                    {lastRollback.rollback_reason}
                  </span>
                {/if}
                <div class="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={openingLogs}
                    onclick={() => void handleOpenLogs()}>
                    <FileTextIcon data-icon="inline-start" />
                    {m.workers_desktop_open_logs()}
                  </Button>
                  <Button type="button" variant="ghost" size="sm" onclick={() => (lastRollback = null)}>
                    {m.common_close()}
                  </Button>
                </div>
              </Alert.Description>
            </Alert.Root>
          {/if}

          {#if operationProgress}
            <div class="flex flex-col gap-2" data-slot="desktop-worker-operation-progress" aria-live="polite">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex min-w-0 flex-wrap items-center gap-2">
                  <StatusIndicator compact tone="warning" label={operationStageText} />
                  {#if operationProgress.message}
                    <span class="truncate text-xs text-muted-foreground">{operationProgress.message}</span>
                  {/if}
                </div>
                {#if operationProgress.total_bytes != null && operationProgress.total_bytes > 0}
                  <span class="font-technical text-xs text-muted-foreground tabular-nums">
                    {formatBytes(operationProgress.completed_bytes)} / {formatBytes(operationProgress.total_bytes)}
                    {#if operationPercent != null}
                      ({operationPercent}%)
                    {/if}
                  </span>
                {:else if operationProgress.completed_bytes > 0}
                  <span class="font-technical text-xs text-muted-foreground tabular-nums">
                    {formatBytes(operationProgress.completed_bytes)}
                  </span>
                {/if}
              </div>
              <Progress value={operationPercent} max={100} aria-label={operationStageText} />
            </div>
          {/if}
        </div>
      {/if}

      <!-- Row 1: Sidecar Process State & Quick Controls -->
      <SettingRow
        title={m.workers_desktop_process_state_label()}
        description={!desktopState.enabled
          ? m.workers_desktop_disabled_assets_note()
          : desktopState.process_state === 'draining'
            ? m.workers_desktop_draining_note()
            : undefined}
        layout="auto">
        <div class="flex flex-wrap items-center gap-2 @min-[32rem]/setting-row:justify-end">
          {#if processStatus}
            <StatusIndicator compact tone={processStatus.tone} label={processStatus.label} />
          {/if}
          {#if !isRunningOrActive}
            <Button type="button" size="sm" disabled={controlsDisabled} onclick={() => void handleEnable()}>
              {#if hostAction === 'enable'}
                <Spinner data-icon="inline-start" />
              {:else}
                <PlayIcon data-icon="inline-start" />
              {/if}
              {m.workers_desktop_enable_local()}
            </Button>
          {:else}
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={controlsDisabled}
              onclick={() => void handleRestart()}>
              {#if hostAction === 'restart'}
                <Spinner data-icon="inline-start" />
              {:else}
                <RotateCwIcon data-icon="inline-start" />
              {/if}
              {m.workers_desktop_restart_local()}
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={controlsDisabled}
              onclick={() => void handleDisable()}>
              {#if hostAction === 'disable'}
                <Spinner data-icon="inline-start" />
              {:else}
                <PowerIcon data-icon="inline-start" />
              {/if}
              {m.workers_desktop_disable_local()}
            </Button>
          {/if}
        </div>
      </SettingRow>

      <!-- Row 2: Installed Worker Core Version & Update Controls -->
      <SettingRow
        title={m.workers_desktop_core_version_label()}
        hint={m.workers_desktop_core_version_hint()}
        layout="auto">
        <div
          class={updateCheck?.update_available
            ? 'flex min-w-0 flex-col items-start gap-2 @min-[32rem]/setting-row:items-end'
            : 'flex min-w-0 flex-wrap items-center gap-2 @min-[32rem]/setting-row:justify-end'}>
          <div class="flex flex-wrap items-center gap-2">
            {#if desktopState.installed_core_version}
              <TechnicalValue value={`v${desktopState.installed_core_version}`} />
            {:else}
              <span class="text-xs text-muted-foreground">{m.workers_desktop_core_not_installed()}</span>
            {/if}
            {#if updateCheck?.update_available}
              <ArrowRightIcon class="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
              <span class="font-technical text-xs font-medium text-primary tabular-nums">
                v{updateCheck.latest_version}
              </span>
            {:else if updateCheck && !updateCheck.update_available}
              <span class="text-xs text-muted-foreground">{m.workers_desktop_update_up_to_date()}</span>
            {/if}
          </div>

          <div class="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={checkingUpdate || installingCore || operationActive}
              onclick={() => void handleCheckUpdate()}>
              {#if checkingUpdate}
                <Spinner data-icon="inline-start" />
              {:else}
                <RefreshCwIcon data-icon="inline-start" />
              {/if}
              {m.workers_desktop_check_updates()}
            </Button>
            {#if updateCheck?.update_available || showUpgradeRequiredAlert}
              <Button type="button" size="sm" disabled={installingCore || operationActive} onclick={openInstallDialog}>
                {#if installingCore}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <DownloadIcon data-icon="inline-start" />
                {/if}
                {m.workers_desktop_install_update_action()}
              </Button>
            {/if}
          </div>
        </div>
      </SettingRow>

      {#if updateCheckError || updateCheck?.update_available}
        <div class="flex flex-col gap-2.5 border-t border-border/40 px-4 py-3">
          {#if updateCheckError}
            <Alert.Root variant="destructive" data-slot="desktop-worker-update-check-error">
              <TriangleAlertIcon />
              <Alert.Description class="flex flex-col gap-1">
                <span>{updateCheckError.message}</span>
                {#if updateCheckError.rawDetail}
                  <span class="font-technical text-xs [overflow-wrap:anywhere]">{updateCheckError.rawDetail}</span>
                {/if}
              </Alert.Description>
            </Alert.Root>
          {/if}

          {#if updateCheck?.update_available}
            <div class="flex flex-col gap-1.5 text-xs" data-slot="desktop-worker-update-summary">
              <div
                class="flex flex-wrap items-center gap-x-3 gap-y-1 font-technical text-muted-foreground tabular-nums">
                <span>{updateCheck.channel} · {updateCheck.platform}</span>
                {#if updateCheck.artifact_size != null && updateCheck.artifact_size > 0}
                  <span>{m.workers_desktop_update_size({ size: formatBytes(updateCheck.artifact_size) })}</span>
                {/if}
                {#if updateCheck.published_at}
                  <span>{updateCheck.published_at}</span>
                {/if}
              </div>
              {#if updateCheck.notes?.trim()}
                <p
                  class="max-h-28 overflow-y-auto rounded-md border border-border/70 bg-background/60 p-2.5 text-xs leading-relaxed whitespace-pre-wrap text-foreground">
                  {updateCheck.notes.trim()}
                </p>
              {/if}
            </div>
          {/if}
        </div>
      {/if}

      <!-- Row 3: Offline Package Import -->
      <SettingRow
        title={m.workers_desktop_offline_import_label()}
        hint={m.workers_desktop_offline_import_hint()}
        layout="inline">
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={operationActive || installingCore}
          onclick={openOfflineDialog}>
          <PackagePlusIcon data-icon="inline-start" />
          {m.workers_desktop_offline_import_action()}
        </Button>
      </SettingRow>

      <!-- Row 4: Runtime Storage Root & Cross-Page Link to Settings -->
      <SettingRow title={m.workers_desktop_runtime_root_label()} layout="auto">
        {#snippet note()}
          <div class="mt-0.5 min-w-0">
            <TechnicalValue
              value={desktopState.runtime_root || '—'}
              copyable
              class="max-w-full text-muted-foreground" />
          </div>
        {/snippet}
        <Button variant="outline" size="sm" href={runtimeSettingsHref}>
          {m.workers_desktop_runtime_root_manage()}
          <ArrowUpRightIcon data-icon="inline-end" />
        </Button>
      </SettingRow>
    {/if}
  </SettingsSection>

  <!-- Core Update Install Dialog -->
  <Dialog.Root open={installDialogOpen} onOpenChange={handleInstallDialogOpenChange}>
    <Dialog.Content
      data-slot="desktop-worker-core-update-dialog"
      class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg"
      showCloseButton={!installingCore}>
      <Dialog.Header>
        <Dialog.Title>{m.workers_desktop_install_dialog_title()}</Dialog.Title>
        <Dialog.Description>
          {#if updateCheck?.latest_version}
            {m.workers_desktop_install_dialog_desc_version({
              current: desktopState?.installed_core_version
                ? `v${desktopState.installed_core_version}`
                : m.workers_desktop_core_not_installed(),
              target: updateCheck.latest_version,
            })}
          {:else}
            {m.workers_desktop_install_dialog_desc_latest()}
          {/if}
        </Dialog.Description>
      </Dialog.Header>

      <div class="flex flex-col gap-4 py-1">
        <div
          class="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/80 bg-muted/35 px-3 py-2.5 text-xs">
          <span class="font-medium text-muted-foreground">{m.workers_desktop_install_active_workload_label()}</span>
          <span
            class={[
              'font-technical tabular-nums',
              totalActiveWork > 0 ? 'font-medium text-foreground' : 'text-muted-foreground',
            ]}>
            {totalActiveWork > 0
              ? m.workers_desktop_install_active_workload_counts({
                  tasks: activeTaskCount,
                  downloads: activeDownloadCount,
                })
              : m.workers_desktop_install_active_workload_idle()}
          </span>
        </div>

        <Field.Field>
          <Field.Label>{m.workers_desktop_install_drain_mode_label()}</Field.Label>
          <SegmentedControl
            options={drainModeOptions}
            value={installDrainMode}
            ariaLabel={m.workers_desktop_install_drain_mode_label()}
            disabled={installingCore}
            onValueChange={(next: CoreUpdateDrainMode) => {
              installDrainMode = next
            }} />
          <Field.Description class={installDrainMode === 'force' ? 'text-warning' : undefined}>
            {installDrainMode === 'graceful'
              ? m.workers_desktop_install_drain_graceful_note()
              : m.workers_desktop_install_drain_force_note()}
          </Field.Description>
        </Field.Field>

        {#if installError}
          <Alert.Root variant="destructive" data-slot="desktop-worker-install-error">
            <TriangleAlertIcon />
            <Alert.Description class="flex flex-col gap-1">
              <div class="flex flex-wrap items-center gap-2">
                <span>{installError.message}</span>
                {#if installError.code}
                  <Badge variant="outline" class="font-technical text-[11px]">{installError.code}</Badge>
                {/if}
              </div>
              {#if installError.rawDetail}
                <span class="font-technical text-xs [overflow-wrap:anywhere]">{installError.rawDetail}</span>
              {/if}
            </Alert.Description>
          </Alert.Root>
        {/if}
      </div>

      <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
        <Button
          type="button"
          variant="outline"
          disabled={installingCore}
          onclick={() => handleInstallDialogOpenChange(false)}>
          {m.common_cancel()}
        </Button>
        <Button type="button" disabled={installingCore} onclick={() => void handleInstallCoreUpdate()}>
          {#if installingCore}
            <Spinner data-icon="inline-start" />
          {:else}
            <DownloadIcon data-icon="inline-start" />
          {/if}
          {m.workers_desktop_install_update_action()}
        </Button>
      </Dialog.Footer>
    </Dialog.Content>
  </Dialog.Root>

  <!-- Offline Package Import Dialog -->
  <Dialog.Root open={offlineDialogOpen} onOpenChange={handleOfflineDialogOpenChange}>
    <Dialog.Content
      data-slot="desktop-worker-offline-import-dialog"
      class="max-w-[calc(100%-2rem)]! sm:max-w-xl! shadow-lg"
      showCloseButton={!importingOffline && !pickingOfflineField}>
      <Dialog.Header>
        <Dialog.Title>{m.workers_desktop_offline_dialog_title()}</Dialog.Title>
        <Dialog.Description>{m.workers_desktop_offline_dialog_desc()}</Dialog.Description>
      </Dialog.Header>

      <form class="flex min-w-0 flex-col gap-4" onsubmit={handleImportOfflinePackage}>
        <fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled={importingOffline}>
          <Field.Field>
            <Field.Label>{m.workers_desktop_offline_kind_label()}</Field.Label>
            <SegmentedControl
              options={offlineKindOptions}
              value={effectiveOfflineKind}
              ariaLabel={m.workers_desktop_offline_kind_label()}
              disabled={importingOffline}
              onValueChange={(next: OfflinePackageKind) => {
                offlineKind = next
                offlineError = null
              }} />
          </Field.Field>

          <Field.Field>
            <Field.Label for="offline-import-archive">{m.workers_desktop_offline_archive_label()}</Field.Label>
            <div class="flex items-center gap-2">
              <Input
                id="offline-import-archive"
                class="min-w-0 flex-1 font-technical text-xs"
                bind:value={offlineArchivePath}
                placeholder={m.workers_desktop_offline_archive_placeholder()}
                autocomplete="off" />
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={importingOffline || pickingOfflineField !== null}
                onclick={() => void pickOfflineArchive()}>
                {#if pickingOfflineField === 'archive'}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <FolderOpenIcon data-icon="inline-start" />
                {/if}
                {m.workers_desktop_offline_browse()}
              </Button>
            </div>
          </Field.Field>

          {#if requiresMinisign}
            <Field.Field>
              <Field.Label for="offline-import-signature" hint={m.workers_desktop_offline_signature_hint()}>
                {m.workers_desktop_offline_signature_label()}
              </Field.Label>
              <div class="flex items-center gap-2">
                <Input
                  id="offline-import-signature"
                  class="min-w-0 flex-1 font-technical text-xs"
                  bind:value={offlineSignaturePath}
                  placeholder={m.workers_desktop_offline_signature_placeholder()}
                  autocomplete="off" />
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={importingOffline || pickingOfflineField !== null}
                  onclick={() => void pickOfflineSignature()}>
                  {#if pickingOfflineField === 'signature'}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <FolderOpenIcon data-icon="inline-start" />
                  {/if}
                  {m.workers_desktop_offline_browse()}
                </Button>
              </div>
            </Field.Field>
          {/if}

          {#if effectiveOfflineKind === 'worker_core'}
            <Field.Field>
              <Field.Label>{m.workers_desktop_install_drain_mode_label()}</Field.Label>
              <SegmentedControl
                options={drainModeOptions}
                value={offlineDrainMode}
                ariaLabel={m.workers_desktop_install_drain_mode_label()}
                disabled={importingOffline}
                onValueChange={(next: CoreUpdateDrainMode) => {
                  offlineDrainMode = next
                }} />
              <Field.Description class={offlineDrainMode === 'force' ? 'text-warning' : undefined}>
                {offlineDrainMode === 'graceful'
                  ? m.workers_desktop_install_drain_graceful_note()
                  : m.workers_desktop_install_drain_force_note()}
              </Field.Description>
            </Field.Field>
          {:else}
            <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <Field.Field>
                <Field.Label for="offline-import-version" hint={m.workers_desktop_offline_version_hint()}>
                  {m.workers_desktop_offline_version_label()}
                </Field.Label>
                <Input
                  id="offline-import-version"
                  class="font-technical text-xs"
                  bind:value={offlineVersion}
                  placeholder={m.workers_default_placeholder()}
                  autocomplete="off" />
              </Field.Field>

              {#if effectiveOfflineKind === 'engine_audio'}
                <Field.Field>
                  <Field.Label>{m.workers_desktop_offline_variant_label()}</Field.Label>
                  <Select.Root
                    type="single"
                    value={offlineVariant}
                    disabled={importingOffline}
                    onValueChange={(val: string) => {
                      offlineVariant = val
                    }}>
                    <Select.Trigger class="w-full" aria-label={m.workers_desktop_offline_variant_label()}>
                      {offlineVariant === 'auto'
                        ? m.workers_desktop_offline_variant_auto()
                        : offlineVariant.toUpperCase()}
                    </Select.Trigger>
                    <Select.Content>
                      <Select.Item value="auto">{m.workers_desktop_offline_variant_auto()}</Select.Item>
                      <Select.Item value="cpu">CPU</Select.Item>
                      <Select.Item value="vulkan">Vulkan</Select.Item>
                      <Select.Item value="cuda">CUDA</Select.Item>
                      <Select.Item value="metal">Metal</Select.Item>
                    </Select.Content>
                  </Select.Root>
                </Field.Field>
              {/if}
            </div>
          {/if}
        </fieldset>

        {#if offlineError}
          <Alert.Root variant="destructive" data-slot="desktop-worker-offline-error">
            <TriangleAlertIcon />
            <Alert.Description class="flex flex-col gap-1">
              <div class="flex flex-wrap items-center gap-2">
                <span>{offlineError.message}</span>
                {#if offlineError.code}
                  <Badge variant="outline" class="font-technical text-[11px]">{offlineError.code}</Badge>
                {/if}
              </div>
              {#if offlineError.rawDetail}
                <span class="font-technical text-xs [overflow-wrap:anywhere]">{offlineError.rawDetail}</span>
              {/if}
            </Alert.Description>
          </Alert.Root>
        {/if}

        <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
          <Button
            type="button"
            variant="outline"
            disabled={importingOffline || pickingOfflineField !== null}
            onclick={() => handleOfflineDialogOpenChange(false)}>
            {m.common_cancel()}
          </Button>
          <Button
            type="submit"
            disabled={importingOffline || pickingOfflineField !== null || !offlineArchivePath.trim()}>
            {#if importingOffline}
              <Spinner data-icon="inline-start" />
            {:else}
              <PackagePlusIcon data-icon="inline-start" />
            {/if}
            {m.workers_desktop_offline_submit()}
          </Button>
        </Dialog.Footer>
      </form>
    </Dialog.Content>
  </Dialog.Root>
{/if}
