<script lang="ts">
import RoutePage from '@dawnroof/ui/components/route-page'
import AlertTriangleIcon from '@lucide/svelte/icons/alert-triangle'
import CopyIcon from '@lucide/svelte/icons/copy'
import FileTextIcon from '@lucide/svelte/icons/file-text'
import LogOutIcon from '@lucide/svelte/icons/log-out'
import RotateCcwIcon from '@lucide/svelte/icons/rotate-ccw'
import { onMount, tick } from 'svelte'
import type { MouseEventHandler } from 'svelte/elements'

import { CopyGestureRequired, copyText } from '#lib/clipboard.js'
import BrandMark from '@dawnroof/ui/components/brand-mark'
import BrandWordmark from '@dawnroof/ui/components/brand-wordmark'
import StartupProgress from '#lib/components/startup-progress.svelte'
import WindowControls from '#lib/components/window-controls.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import {
  canExportMigrationReport,
  exportMigrationReport,
  listenForUpgradeClose,
  upgradeGuidance,
  exitDesktop,
  openDesktopLogs,
  restartDesktop,
} from '#lib/desktop-startup.js'
import type { DesktopStartupStage, DesktopStartupState } from '#lib/desktop-startup.js'
import * as m from '#lib/paraglide/messages.js'
import { useShellWindow } from '#lib/shell-window.svelte.js'

let { state: startup }: { state: DesktopStartupState } = $props()

const host = useShellWindow()
const { windowChrome, translucentChrome } = host
let pendingAction = $state<'restart' | 'exit' | 'logs' | 'report' | null>(null)
let feedback = $state.raw<{ message: string; error: boolean } | null>(null)
let confirmExit = $state(false)
let exiting = $state(false)
let retryReport: string | undefined
let closeListenerFailed = $state(false)
const upgrade = $derived(startup.stage === 'database_upgrade')
const upgrading = $derived(upgrade && startup.status === 'starting')

onMount(() => {
  const stop = listenForUpgradeClose(
    () => (exiting ? 'exiting' : startup.status),
    () => {
      confirmExit = true
      return tick()
    },
    () => void runAction('exit'),
  ).catch(() => {
    closeListenerFailed = true
  })
  return () => {
    void stop.then((unlisten) => unlisten?.()).catch(() => console.warn('Could not remove upgrade close listener'))
  }
})

function requestExit(): void {
  if (exiting) return
  if (upgrading) confirmExit = true
  else void runAction('exit')
}

const stage = $derived(stageLabel(startup.stage))
const technicalDiagnostics = $derived.by(() => {
  const diagnostics = [
    `${m.desktop_startup_technical_stage()}: ${stage}`,
    `${m.desktop_startup_technical_code()}: ${startup.error?.code ?? startup.stage}`,
    `${m.desktop_startup_technical_details()}: ${startup.error?.details || m.desktop_startup_technical_unavailable()}`,
  ]
  if (startup.logPath) diagnostics.push(`${m.desktop_startup_technical_log()}: ${startup.logPath}`)
  return diagnostics.join('\n')
})

function stageLabel(value: DesktopStartupStage): string {
  switch (value) {
    case 'data_directory':
      return m.desktop_startup_stage_data_directory()
    case 'database_upgrade':
      return m.desktop_startup_stage_database_upgrade()
    case 'gateway':
      return m.desktop_startup_stage_gateway()
    case 'session':
      return m.desktop_startup_stage_session()
    case 'http':
      return m.desktop_startup_stage_http()
    case 'desktop':
      return m.desktop_startup_stage_desktop()
  }
}

function failureImpact(value: DesktopStartupStage): string {
  switch (value) {
    case 'data_directory':
      return m.desktop_startup_failure_data_directory()
    case 'database_upgrade':
      return upgradeGuidance(startup.error?.code)
    case 'gateway':
      return m.desktop_startup_failure_gateway()
    case 'session':
      return m.desktop_startup_failure_session()
    case 'http':
      return m.desktop_startup_failure_http()
    case 'desktop':
      return m.desktop_startup_failure_desktop()
  }
}

const handleExportReport: MouseEventHandler<HTMLElement> = ({ currentTarget }) => void exportReport(currentTarget)
const handleCopyDiagnostics: MouseEventHandler<HTMLElement> = ({ currentTarget }) => void copyDiagnostics(currentTarget)

async function exportReport(trigger: HTMLElement): Promise<void> {
  pendingAction = 'report'
  feedback = null
  const report = retryReport ?? exportMigrationReport()
  retryReport = undefined
  try {
    await copyText(report, trigger)
    feedback = { message: m.desktop_startup_upgrade_exported(), error: false }
  } catch (error) {
    if (error instanceof CopyGestureRequired) {
      retryReport = await report
      feedback = { message: m.desktop_startup_upgrade_copy_again(), error: false }
    } else {
      feedback = { message: m.desktop_startup_upgrade_export_failed(), error: true }
    }
  } finally {
    pendingAction = null
  }
}

async function copyDiagnostics(trigger: HTMLElement): Promise<void> {
  try {
    await copyText(technicalDiagnostics, trigger)
    feedback = { message: m.desktop_startup_diagnostics_copied(), error: false }
  } catch {
    feedback = { message: m.desktop_startup_diagnostics_copy_failed(), error: true }
  }
}

async function runAction(action: 'restart' | 'exit' | 'logs'): Promise<void> {
  if (exiting) return
  if (action === 'exit' && startup.status === 'starting' && (upgrade || confirmExit)) exiting = true
  pendingAction = action
  feedback = null
  try {
    if (action === 'restart') await restartDesktop()
    else if (action === 'exit') await exitDesktop()
    else await openDesktopLogs()
  } catch {
    exiting = false
    feedback = {
      message:
        action === 'restart'
          ? m.desktop_startup_restart_failed()
          : action === 'exit'
            ? m.desktop_startup_exit_failed()
            : m.desktop_startup_open_logs_failed(),
      error: true,
    }
  } finally {
    pendingAction = null
  }
}
</script>

<div
  class={[
    'relative flex h-svh min-h-0 flex-col overflow-hidden text-foreground',
    translucentChrome ? 'bg-transparent' : 'bg-background',
    host.showFrame ? 'shell-window-frame' : '',
  ]}
  data-testid="desktop-startup"
  data-status={startup.status}>
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <header
    class="relative z-40 flex h-(--shell-titlebar-height) shrink-0 select-none items-stretch bg-(--shell-chrome-bg)"
    onmousedown={(event) => windowChrome.startDrag(event)}
    ondblclick={(event) => windowChrome.toggleMaximize(event)}>
    <div
      class={[
        'flex min-w-0 items-center gap-2 px-(--shell-gutter) transition-[padding] duration-200 ease-[cubic-bezier(0.2,0,0,1)]',
        host.trafficLights ? 'ps-20' : '',
      ]}
      role="img"
      aria-label={m.common_brand_aria_label()}>
      <div class="contents" aria-hidden="true">
        <BrandMark class="size-6" state={startup.status === 'starting' ? 'running' : 'static'} />
        <BrandWordmark class="text-sm" />
      </div>
    </div>
    <div class="min-w-0 flex-1"></div>
    {#if windowChrome.controls === 'custom'}
      <WindowControls
        isMaximized={host.maximized}
        minimizeLabel={m.app_shell_minimize_window()}
        maximizeLabel={m.app_shell_maximize_window()}
        restoreLabel={m.app_shell_restore_window()}
        closeLabel={m.app_shell_close_window()}
        onMinimize={windowChrome.minimize}
        onToggleMaximize={() => windowChrome.toggleMaximize()}
        onClose={requestExit} />
    {/if}
  </header>

  <div
    class="relative flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden after:pointer-events-none after:absolute after:inset-0 after:z-30 after:shadow-[inset_0_1px_0_0_var(--shell-main-border)]">
    <RoutePage variant="standalone" class="flex-1 overflow-y-auto">
      <section class="m-auto flex w-full min-w-0 max-w-2xl flex-col gap-6" aria-labelledby="desktop-startup-title">
        {#if exiting || startup.status === 'starting'}
          <div class="flex items-center gap-4">
            <div class="flex size-10 shrink-0 items-center justify-center rounded-lg border bg-card">
              <Spinner class="size-5" />
            </div>
            <h1 id="desktop-startup-title" class="font-structural min-w-0 text-2xl font-semibold text-balance">
              {exiting
                ? m.desktop_startup_upgrade_stopping()
                : upgrade
                  ? m.desktop_startup_upgrade_title()
                  : m.desktop_startup_starting_title()}
            </h1>
          </div>
          {#if !exiting}
            <StartupProgress
              progress={startup.progress ?? { phase: startup.stage, label: stage, completed: 0, total: null }} />
          {/if}
          {#if !exiting && upgrading && closeListenerFailed}
            <Button class="self-end" variant="outline" onclick={requestExit}>{m.desktop_startup_exit()}</Button>
          {/if}
        {:else}
          <div class="flex items-start gap-4" role="alert">
            <div
              class="flex size-10 shrink-0 items-center justify-center rounded-lg border border-destructive/40 text-destructive">
              <AlertTriangleIcon aria-hidden="true" />
            </div>
            <div class="min-w-0">
              <p class="font-structural text-xs font-semibold text-destructive">{stage}</p>
              <h1 id="desktop-startup-title" class="font-structural mt-1 text-2xl font-semibold text-balance">
                {m.desktop_startup_failed_title()}
              </h1>
              <p class="mt-2 text-sm text-pretty">{failureImpact(startup.stage)}</p>
              <p class="mt-2 text-sm text-muted-foreground text-pretty">
                {upgrade ? m.desktop_startup_upgrade_safe() : m.desktop_startup_failed_action()}
              </p>
            </div>
          </div>

          {#if !upgrade}
            <details class="rounded-lg border bg-card px-4 py-3">
              <summary class="cursor-pointer py-2 font-medium">
                {m.desktop_startup_technical_summary()}
              </summary>
              <pre
                class="mt-3 overflow-x-auto border-t pt-3 font-mono text-xs whitespace-pre-wrap text-muted-foreground">{technicalDiagnostics}</pre>
              <div class="mt-3 flex flex-wrap gap-2">
                <Button data-testid="startup-copy" variant="outline" size="sm" onclick={handleCopyDiagnostics}>
                  <CopyIcon data-icon="inline-start" />
                  {m.desktop_startup_copy_diagnostics()}
                </Button>
                {#if startup.logPath}
                  <Button
                    data-testid="startup-logs"
                    variant="outline"
                    size="sm"
                    disabled={pendingAction !== null}
                    aria-busy={pendingAction === 'logs'}
                    onclick={() => void runAction('logs')}>
                    {#if pendingAction === 'logs'}
                      <Spinner data-icon="inline-start" />
                    {:else}
                      <FileTextIcon data-icon="inline-start" />
                    {/if}
                    {m.desktop_startup_open_logs()}
                  </Button>
                {/if}
              </div>
            </details>
          {/if}

          <div class="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:justify-end">
            {#if upgrade && startup.logPath}
              <Button
                variant="outline"
                disabled={pendingAction !== null}
                aria-busy={pendingAction === 'logs'}
                onclick={() => void runAction('logs')}>
                {#if pendingAction === 'logs'}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <FileTextIcon data-icon="inline-start" />
                {/if}
                {m.desktop_startup_open_logs()}
              </Button>
            {/if}
            {#if canExportMigrationReport(startup)}
              <Button
                variant="outline"
                disabled={pendingAction !== null}
                aria-busy={pendingAction === 'report'}
                title={m.desktop_startup_upgrade_copy_hint()}
                onclick={handleExportReport}>
                {#if pendingAction === 'report'}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <CopyIcon data-icon="inline-start" />
                {/if}
                {m.desktop_startup_upgrade_export()}
              </Button>
            {/if}
            <Button
              data-testid="startup-exit"
              variant="outline"
              disabled={pendingAction !== null}
              aria-busy={pendingAction === 'exit'}
              onclick={() => void runAction('exit')}>
              {#if pendingAction === 'exit'}
                <Spinner data-icon="inline-start" />
              {:else}
                <LogOutIcon data-icon="inline-start" />
              {/if}
              {m.desktop_startup_exit()}
            </Button>
            <Button
              data-testid="startup-restart"
              disabled={pendingAction !== null}
              aria-busy={pendingAction === 'restart'}
              onclick={() => void runAction('restart')}>
              {#if pendingAction === 'restart'}
                <Spinner data-icon="inline-start" />
              {:else}
                <RotateCcwIcon data-icon="inline-start" />
              {/if}
              {m.desktop_startup_restart()}
            </Button>
          </div>
        {/if}

        {#if feedback}
          <p
            class={['text-sm', feedback.error ? 'text-destructive' : 'text-signal']}
            role={feedback.error ? 'alert' : 'status'}
            aria-live="polite">
            {feedback.message}
          </p>
        {/if}
      </section>
    </RoutePage>
  </div>
</div>

{#if startup.status === 'starting' && !exiting && (upgrade || confirmExit)}
  <AlertDialog.Root bind:open={confirmExit}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.desktop_startup_upgrade_exit_title()}</AlertDialog.Title>
        <AlertDialog.Description>{m.desktop_startup_upgrade_exit_description()}</AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>{m.desktop_startup_upgrade_continue()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={() => void runAction('exit')}>
          {m.desktop_startup_exit()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>
{/if}
