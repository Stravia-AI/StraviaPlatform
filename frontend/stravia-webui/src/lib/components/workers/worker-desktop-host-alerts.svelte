<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import DownloadIcon from '@lucide/svelte/icons/download'
import FileTextIcon from '@lucide/svelte/icons/file-text'
import RotateCwIcon from '@lucide/svelte/icons/rotate-cw'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'

import {
  desktopWorkerProgressPercent,
  detectLastExitKind,
  isDesktopSidecarOperationActive,
  type DesktopWorkerCoreInstallResult,
  type DesktopWorkerState,
} from '#lib/desktop-worker.js'
import { desktopOperationStageLabel } from '#lib/desktop-worker-presentation.js'
import { formatBytes } from '#lib/format.js'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  desktopState: DesktopWorkerState
  /** `'banner'` renders full-width standalone alerts (Overview tab); `'embedded'` fits inside a SettingsSection panel. */
  layout?: 'banner' | 'embedded'
  /** Disables restart / update buttons while a host operation or install is in flight. */
  controlsDisabled?: boolean
  updateDisabled?: boolean
  restarting?: boolean
  openingLogs?: boolean
  /** Optional rollback notice from an in-session core update or offline import. */
  lastRollback?: DesktopWorkerCoreInstallResult | null
  onDismissRollback?: () => void
  onUpdateCore?: () => void
  onRestart?: () => void
  onOpenLogs?: () => void
}

let {
  desktopState,
  layout = 'banner',
  controlsDisabled = false,
  updateDisabled = false,
  restarting = false,
  openingLogs = false,
  lastRollback = null,
  onDismissRollback,
  onUpdateCore,
  onRestart,
  onOpenLogs,
}: Props = $props()

const operationProgress = $derived(
  isDesktopSidecarOperationActive(desktopState.operation_progress) ? desktopState.operation_progress : null,
)
const operationPercent = $derived(desktopWorkerProgressPercent(operationProgress))
const operationStageText = $derived(
  operationProgress ? desktopOperationStageLabel(operationProgress.stage, undefined, operationProgress.kind) : '',
)

const lastExitKind = $derived(detectLastExitKind(desktopState.last_exit_error))
const showUpgradeRequiredAlert = $derived(desktopState.process_state === 'upgrade_required')
const showExitAlert = $derived(
  !showUpgradeRequiredAlert &&
    (desktopState.process_state === 'crashed_backoff_stopped' || Boolean(desktopState.last_exit_error)),
)
const hasVisibleAlerts = $derived(
  showUpgradeRequiredAlert || showExitAlert || Boolean(lastRollback) || Boolean(operationProgress),
)
const isBanner = $derived(layout === 'banner')
const alertDescriptionClass = $derived(
  isBanner
    ? 'flex flex-col items-start gap-2.5 lg:flex-row lg:items-center lg:justify-between lg:gap-4'
    : 'flex flex-col items-start gap-2.5',
)
</script>

{#if hasVisibleAlerts}
  <div
    class={isBanner ? 'flex min-w-0 flex-col gap-3' : 'flex flex-col gap-3 border-b border-border/60 p-4'}
    data-slot={isBanner ? 'desktop-worker-overview-alerts' : 'desktop-worker-host-alerts'}>
    {#if showUpgradeRequiredAlert}
      <Alert.Root variant="warning" data-slot="desktop-worker-upgrade-required">
        <TriangleAlertIcon />
        <Alert.Title>{m.workers_desktop_upgrade_required_title()}</Alert.Title>
        <Alert.Description class={alertDescriptionClass}>
          <div class="flex min-w-0 flex-col gap-1">
            <span>{m.workers_desktop_upgrade_required_desc()}</span>
            {#if desktopState.last_exit_error}
              <span class="font-technical text-xs text-muted-foreground [overflow-wrap:anywhere]">
                {desktopState.last_exit_error}
              </span>
            {/if}
          </div>
          <div class="flex shrink-0 flex-wrap items-center gap-2">
            {#if onUpdateCore}
              <Button type="button" size="sm" disabled={updateDisabled} onclick={onUpdateCore}>
                <DownloadIcon data-icon="inline-start" />
                {m.workers_desktop_update_core_action()}
              </Button>
            {/if}
            {#if onOpenLogs}
              <Button type="button" variant="outline" size="sm" disabled={openingLogs} onclick={onOpenLogs}>
                {#if openingLogs}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <FileTextIcon data-icon="inline-start" />
                {/if}
                {m.workers_desktop_open_logs()}
              </Button>
            {/if}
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
            {m.workers_desktop_crashed_backoff_title({ count: Math.max(desktopState.consecutive_crash_count, 5) })}
          {:else if lastExitKind === 'revoked'}
            {m.workers_desktop_exit_revoked_title()}
          {:else if lastExitKind === 'config_error'}
            {m.workers_desktop_exit_config_title()}
          {:else}
            {m.workers_desktop_exit_generic_title()}
          {/if}
        </Alert.Title>
        <Alert.Description class={alertDescriptionClass}>
          <div class="flex min-w-0 flex-col gap-1">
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
          </div>
          <div class="flex shrink-0 flex-wrap items-center gap-2">
            {#if onRestart}
              <Button type="button" size="sm" disabled={controlsDisabled} onclick={onRestart}>
                {#if restarting}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <RotateCwIcon data-icon="inline-start" />
                {/if}
                {m.workers_desktop_restart_local()}
              </Button>
            {/if}
            {#if onOpenLogs}
              <Button type="button" variant="outline" size="sm" disabled={openingLogs} onclick={onOpenLogs}>
                {#if openingLogs}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <FileTextIcon data-icon="inline-start" />
                {/if}
                {m.workers_desktop_open_logs()}
              </Button>
            {/if}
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
            {m.workers_desktop_rollback_desc({ target: lastRollback.installed_version, previous: rollbackTarget })}
          </span>
          {#if lastRollback.rollback_reason}
            <span class="font-technical text-xs text-muted-foreground [overflow-wrap:anywhere]">
              {lastRollback.rollback_reason}
            </span>
          {/if}
          <div class="flex flex-wrap items-center gap-2">
            {#if onOpenLogs}
              <Button type="button" variant="outline" size="sm" disabled={openingLogs} onclick={onOpenLogs}>
                {#if openingLogs}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <FileTextIcon data-icon="inline-start" />
                {/if}
                {m.workers_desktop_open_logs()}
              </Button>
            {/if}
            {#if onDismissRollback}
              <Button type="button" variant="ghost" size="sm" onclick={onDismissRollback}>
                {m.common_close()}
              </Button>
            {/if}
          </div>
        </Alert.Description>
      </Alert.Root>
    {/if}

    {#if operationProgress}
      <div
        class={isBanner
          ? 'flex flex-col gap-2 rounded-lg border border-border/80 bg-card px-4 py-3'
          : 'flex flex-col gap-2'}
        data-slot="desktop-worker-operation-progress"
        aria-live="polite">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <StatusIndicator compact tone="warning" label={operationStageText} />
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
