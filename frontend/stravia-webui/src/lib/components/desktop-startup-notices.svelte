<script lang="ts">
import AlertTriangleIcon from '@lucide/svelte/icons/alert-triangle'
import FileTextIcon from '@lucide/svelte/icons/file-text'
import XIcon from '@lucide/svelte/icons/x'

import { onMount } from 'svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import {
  dismissLegacyBackupNotice,
  getLegacyBackupNotice,
  openDesktopLogs,
  type LegacyBackupNotice,
} from '#lib/desktop-startup.js'
import { formatBytes } from '#lib/format.js'
import type { DesktopStartupState, DesktopStartupWarning } from '#lib/desktop-startup.js'
import * as m from '#lib/paraglide/messages.js'

let { state: startup }: { state: DesktopStartupState } = $props()

let dismissed = $state<string[]>([])
let openingLogs = $state(false)
let openLogsFailed = $state(false)
let backup = $state.raw<LegacyBackupNotice | null>(null)
let deleting = $state(false)
let deleteFailed = $state(false)

onMount(() => {
  void getLegacyBackupNotice()
    .then((notice) => {
      backup = notice
    })
    .catch(() => console.warn('Could not check backup availability'))
})

async function dismissBackup(action: 'later' | 'confirmed-delete'): Promise<void> {
  if (!backup || deleting) return
  deleting = true
  deleteFailed = false
  try {
    await dismissLegacyBackupNotice(action)
    backup = null
  } catch {
    deleteFailed = true
  } finally {
    deleting = false
  }
}

const visibleWarnings = $derived(
  startup.warnings
    .map((warning, index) => ({ id: `${warning.code}-${index}`, warning }))
    .filter(({ id }) => !dismissed.includes(id)),
)
const showPreviousFailure = $derived(startup.previousFailure && !dismissed.includes('previous-failure'))

function warningLabel(warning: DesktopStartupWarning): string {
  switch (warning.code) {
    case 'autostart':
      return m.desktop_startup_warning_autostart()
    case 'tray':
      return m.desktop_startup_warning_tray()
    case 'icons':
      return m.desktop_startup_warning_icons()
    case 'diagnostics':
      return m.desktop_startup_warning_diagnostics()
    default:
      return m.desktop_startup_warning_unknown()
  }
}

function dismiss(id: string): void {
  dismissed = [...dismissed, id]
}

async function openLogs(): Promise<void> {
  openingLogs = true
  openLogsFailed = false
  try {
    await openDesktopLogs()
  } catch {
    openLogsFailed = true
  } finally {
    openingLogs = false
  }
}
</script>

{#if backup || showPreviousFailure || visibleWarnings.length > 0}
  <section class="mb-6 flex flex-col gap-3" aria-label={m.desktop_startup_notices_label()}>
    {#if backup}
      <Alert.Root>
        <Alert.Title>{m.desktop_startup_backup_title()}</Alert.Title>
        <Alert.Description>
          <p>{m.desktop_startup_backup_description({ size: formatBytes(backup.sizeBytes) })}</p>
          <div class="mt-2 flex flex-wrap gap-2">
            <Button variant="ghost" size="sm" disabled={deleting} onclick={() => void dismissBackup('later')}>
              {m.desktop_startup_backup_later()}
            </Button>
            <AlertDialog.Root>
              <AlertDialog.Trigger disabled={deleting} class={buttonVariants({ variant: 'outline', size: 'sm' })}>
                {m.desktop_startup_backup_delete()}
              </AlertDialog.Trigger>
              <AlertDialog.Content>
                <AlertDialog.Header>
                  <AlertDialog.Title>{m.desktop_startup_backup_confirm()}</AlertDialog.Title>
                  <AlertDialog.Description>{m.desktop_startup_backup_consequence()}</AlertDialog.Description>
                </AlertDialog.Header>
                <AlertDialog.Footer>
                  <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
                  <AlertDialog.Action variant="destructive" onclick={() => void dismissBackup('confirmed-delete')}>
                    {m.desktop_startup_backup_delete()}
                  </AlertDialog.Action>
                </AlertDialog.Footer>
              </AlertDialog.Content>
            </AlertDialog.Root>
          </div>
          {#if deleteFailed}
            <p role="alert" class="text-destructive">{m.desktop_startup_backup_failed()}</p>
          {/if}
        </Alert.Description>
      </Alert.Root>
    {/if}
    {#if showPreviousFailure}
      <Alert.Root variant="warning">
        <AlertTriangleIcon />
        <Alert.Title>{m.desktop_startup_previous_failure_title()}</Alert.Title>
        <Alert.Description>
          <p>{m.desktop_startup_previous_failure_description()}</p>
          {#if startup.logPath}
            <Button
              class="mt-3"
              variant="outline"
              size="sm"
              disabled={openingLogs}
              aria-busy={openingLogs}
              onclick={() => void openLogs()}>
              {#if openingLogs}
                <Spinner data-icon="inline-start" />
              {:else}
                <FileTextIcon data-icon="inline-start" />
              {/if}
              {m.desktop_startup_open_logs()}
            </Button>
          {/if}
        </Alert.Description>
        <Alert.Action>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label={m.desktop_startup_dismiss_notice()}
            title={m.desktop_startup_dismiss_notice()}
            onclick={() => dismiss('previous-failure')}>
            <XIcon />
          </Button>
        </Alert.Action>
      </Alert.Root>
    {/if}

    {#each visibleWarnings as item (item.id)}
      <Alert.Root variant="warning">
        <AlertTriangleIcon />
        <Alert.Title>{m.desktop_startup_warning_title()}</Alert.Title>
        <Alert.Description>
          <p>{warningLabel(item.warning)}</p>
          {#if item.warning.details}
            <p class="mt-1 font-mono text-xs">{item.warning.details}</p>
          {/if}
        </Alert.Description>
        <Alert.Action>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label={m.desktop_startup_dismiss_notice()}
            title={m.desktop_startup_dismiss_notice()}
            onclick={() => dismiss(item.id)}>
            <XIcon />
          </Button>
        </Alert.Action>
      </Alert.Root>
    {/each}

    {#if openLogsFailed}
      <p class="text-sm text-destructive" role="alert">{m.desktop_startup_open_logs_failed()}</p>
    {/if}
  </section>
{/if}
