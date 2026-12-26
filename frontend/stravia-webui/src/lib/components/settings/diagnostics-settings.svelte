<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { createSettingWrite } from './setting-write.js'
import DownloadIcon from '@lucide/svelte/icons/download'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { listen } from '@tauri-apps/api/event'
import { toast } from 'svelte-sonner'
import { onDestroy, onMount } from 'svelte'
import { bindDiagnosticVisibility, observationRequests } from '#lib/observation-session-visibility.js'

import { adminPath } from '#lib/admin-workspace.js'
import { admin, isTauri } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

const requests = observationRequests()
let visible = $state(false)
onMount(() =>
  bindDiagnosticVisibility(requests, (ready) => {
    visible = ready
  }),
)
function conflict(error: unknown) {
  return (
    error &&
    typeof error === 'object' &&
    'status' in error &&
    error.status === 409 &&
    'commit_state' in error &&
    error.commit_state === 'none'
  )
}
const debugKey = ['observation-debug'] as const
const recordingKey = ['performance-recording'] as const
const clearDebug = createSettingWrite(debugKey, (_input: void) => admin.observations.clearDebug())
const saveRecording = createSettingWrite(recordingKey, (enabled: boolean) => admin.performance.setRecording(enabled))
const debugQuery = createQuery(() => ({
  queryKey: debugKey,
  enabled: visible,
  queryFn: ({ signal }) => admin.observations.debug(AbortSignal.any([signal, requests.signal])),
}))
const recordingQuery = createQuery(() => ({
  queryKey: recordingKey,
  enabled: visible,
  queryFn: ({ signal }) => admin.performance.recordingState(AbortSignal.any([signal, requests.signal])),
  refetchInterval: (query) => (query.state.data?.enabled ? 5000 : false),
}))
let changingRecording = $state(false)
let clearingDebug = $state(false)
let verifyingDebug = $state(false)
let verifyingRecording = $state(false)
let clearConfirmOpen = $state(false)
let clearError = $state('')
let downloadingPerformance = $state(false)
let performanceDownloadHref: string | undefined
let performanceDownloadDisposed = false
let performanceDownloadUnlisten: (() => void) | undefined
let cancelPerformanceDownload: (() => void) | undefined

interface DesktopDownloadFinished {
  url: string
  path: string | null
  success: boolean
}

onDestroy(() => {
  performanceDownloadDisposed = true
  cancelPerformanceDownload?.()
  performanceDownloadUnlisten?.()
  performanceDownloadUnlisten = undefined
  if (performanceDownloadHref) URL.revokeObjectURL(performanceDownloadHref)
  performanceDownloadHref = undefined
})

function formatRemaining(ms: number | null | undefined): string {
  const totalSec = ms == null || ms <= 0 ? 0 : Math.ceil(ms / 1000)
  const mins = Math.floor(totalSec / 60)
  const secs = totalSec % 60
  return mins > 0
    ? m.settings_performance_recording_remaining_min_sec({ mins, secs })
    : m.settings_performance_recording_remaining_sec({ secs })
}

async function clearDebugData(): Promise<void> {
  if (clearingDebug || verifyingDebug) return
  clearingDebug = true
  clearError = ''
  try {
    await clearDebug()
    clearConfirmOpen = false
  } catch (error) {
    clearError = localizeBackendErrorMessage(error)
    if (visible && conflict(error)) {
      verifyingDebug = true
      void debugQuery.refetch().finally(() => {
        verifyingDebug = false
      })
    }
  } finally {
    clearingDebug = false
  }
}

async function setRecording(enabled: boolean): Promise<void> {
  if (changingRecording || verifyingRecording) return
  changingRecording = true
  try {
    await saveRecording(enabled)
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
    if (visible && conflict(error)) {
      verifyingRecording = true
      void recordingQuery.refetch().finally(() => {
        verifyingRecording = false
      })
    }
  } finally {
    changingRecording = false
  }
}

async function downloadPerformance(): Promise<void> {
  if (downloadingPerformance) return
  downloadingPerformance = true
  try {
    const signal = requests.signal
    const blob = await admin.performance.export(signal)
    if (signal.aborted || performanceDownloadDisposed) return
    if (performanceDownloadHref) URL.revokeObjectURL(performanceDownloadHref)
    const href = URL.createObjectURL(blob)
    performanceDownloadHref = href
    let completed: PromiseWithResolvers<DesktopDownloadFinished | null> | undefined
    if (isTauri) {
      completed = Promise.withResolvers<DesktopDownloadFinished | null>()
      cancelPerformanceDownload = () => completed?.resolve(null)
      performanceDownloadUnlisten = await listen<DesktopDownloadFinished>('desktop-download-finished', (event) => {
        if (event.payload.url === href) {
          cancelPerformanceDownload = undefined
          completed?.resolve(event.payload)
        }
      })
      if (performanceDownloadDisposed) return
    }
    const link = document.createElement('a')
    link.href = href
    link.download = 'stravia-performance.zip'
    document.body.append(link)
    try {
      link.click()
    } catch (error) {
      if (!isTauri) {
        URL.revokeObjectURL(href)
        performanceDownloadHref = undefined
      }
      throw error
    } finally {
      link.remove()
    }
    if (completed) {
      const result = await completed.promise
      if (!performanceDownloadDisposed && result) {
        if (result.success) {
          toast.success(
            result.path
              ? m.settings_diagnostics_download_saved_to({ path: result.path })
              : m.settings_diagnostics_download_completed(),
          )
        } else {
          toast.error(m.settings_diagnostics_download_failed())
        }
      }
    }
  } catch (error) {
    if (!performanceDownloadDisposed) toast.error(localizeBackendErrorMessage(error))
  } finally {
    performanceDownloadUnlisten?.()
    performanceDownloadUnlisten = undefined
    cancelPerformanceDownload = undefined
    if (isTauri && performanceDownloadHref) {
      URL.revokeObjectURL(performanceDownloadHref)
      performanceDownloadHref = undefined
    }
    downloadingPerformance = false
  }
}
</script>

{#snippet queryFeedback(query: typeof debugQuery | typeof recordingQuery, title: string)}
  {#if query.error}
    <div class="p-4">
      <RequestFailure
        {title}
        message={localizeBackendErrorMessage(query.error)}
        retry={() => query.refetch()}
        retrying={query.isFetching} />
    </div>
  {:else}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {/if}
{/snippet}

<SettingsSection id="diagnostics" title={m.settings_diagnostics()}>
  <SettingRow title={m.app_shell_nav_request_history()} layout="stacked">
    <div class="flex flex-wrap gap-2">
      <Button size="sm" variant="outline" href={adminPath('logs?tab=client-errors')}>
        {m.observation_client_errors()}
      </Button>
      <Button size="sm" variant="outline" href={adminPath('logs?tab=upstream-errors')}>
        {m.observation_upstream_errors()}
      </Button>
      <Button size="sm" variant="outline" href={adminPath('logs?tab=platform-errors')}>
        {m.observation_platform_errors()}
      </Button>
    </div>
  </SettingRow>
  <!-- 两项查询首屏就要各自订阅状态，否则先返回的结果可能因只跟踪了 error 而漏掉更新。 -->
  {#if debugQuery.isSuccess}
    <SettingRow
      title={m.settings_diagnostics_flight_recorder()}
      hint={m.settings_diagnostics_flight_recorder_description({ days: debugQuery.data.retention_days })}
      description={m.settings_diagnostics_storage_summary({
        rolling: formatBytes(debugQuery.data.rolling_bytes),
        pinned: formatBytes(debugQuery.data.pinned_bytes),
        errors: debugQuery.data.pinned_error_count,
      })}>
      <Button
        variant="outline"
        size="sm"
        disabled={clearingDebug || verifyingDebug}
        aria-busy={clearingDebug || verifyingDebug}
        onclick={() => {
          clearError = ''
          clearConfirmOpen = true
        }}>
        {#if clearingDebug}
          <Spinner class="size-3.5" />
        {:else}
          <Trash2Icon class="size-3.5" />
        {/if}
        {m.observation_clear_debug()}
      </Button>
    </SettingRow>
  {:else}
    {@render queryFeedback(debugQuery, m.settings_diagnostics_load_failed())}
  {/if}
  {#if recordingQuery.isSuccess}
    {@const recording = recordingQuery.data}
    <SettingRow
      layout="inline"
      title={m.settings_performance_recording()}
      labelFor="diagnostics-performance-recording"
      hint={m.settings_performance_recording_description()}
      value={recording.enabled
        ? m.settings_performance_recording_active({ remaining: formatRemaining(recording.remaining_ms) })
        : undefined}>
      {#if changingRecording}<Spinner aria-label={m.settings_saving()} />{/if}
      <Switch
        id="diagnostics-performance-recording"
        disabled={changingRecording || verifyingRecording}
        aria-busy={changingRecording || verifyingRecording}
        bind:checked={() => recording.enabled, (enabled: boolean) => void setRecording(enabled)} />
    </SettingRow>
  {:else}
    {@render queryFeedback(recordingQuery, m.settings_performance_recording())}
  {/if}
  <SettingRow title={m.settings_performance_data()}>
    <Button
      variant="outline"
      size="sm"
      disabled={downloadingPerformance}
      aria-busy={downloadingPerformance}
      onclick={() => {
        void downloadPerformance()
      }}>
      {#if downloadingPerformance}
        <Spinner class="size-3.5" />
      {:else}
        <DownloadIcon class="size-3.5" />
      {/if}
      {m.settings_diagnostics_download_performance()}
    </Button>
  </SettingRow>
</SettingsSection>

<AlertDialog.Root bind:open={clearConfirmOpen} pending={clearingDebug}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.observation_clear_debug()}</AlertDialog.Title>
      <AlertDialog.Description>
        {m.observation_clear_debug_warning({ retained: formatBytes(debugQuery.data?.retained_bytes ?? 0) })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    {#if clearError}<Field.Error>{clearError}</Field.Error>{/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={verifyingDebug} variant="destructive" onclick={() => void clearDebugData()}>
        {m.observation_clear_debug()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
