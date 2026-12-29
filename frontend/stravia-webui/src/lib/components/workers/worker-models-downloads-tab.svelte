<script lang="ts">
import { needsVerification } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import { onDestroy } from 'svelte'
import PauseIcon from '@lucide/svelte/icons/pause'
import PlayIcon from '@lucide/svelte/icons/play'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import RotateCwIcon from '@lucide/svelte/icons/rotate-cw'
import Settings2Icon from '@lucide/svelte/icons/settings-2'
import XIcon from '@lucide/svelte/icons/x'
import { toast } from 'svelte-sonner'

import { admin, runWorkerWrite, workerWriteGuard } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import { TEXT_ENGINE, textErrorHint, workerBindingBlocker } from '#lib/worker-text.js'
import type { WorkerDetailView, WorkerModelInventoryItem } from '#lib/types/worker.js'
import {
  downloadProgressPercent,
  isActiveDownloadStatus,
  downloadStageLabel,
  downloadStatusPresentation,
  type LiveDownloadJob,
} from '#lib/worker-models-workspace.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  worker: WorkerDetailView
  jobs: LiveDownloadJob[]
  installedModels: WorkerModelInventoryItem[]
  isPending: boolean
  isFetching: boolean
  isError: boolean
  error: unknown
  onRefetch: () => void | Promise<unknown>
  onOpenDownloadSettings: () => void
  onOpenBindRoute: (model: WorkerModelInventoryItem) => void
  onGoToDiscover: () => void
}

let {
  worker,
  jobs,
  installedModels,
  isPending,
  isFetching,
  isError,
  error,
  onRefetch,
  onOpenDownloadSettings,
  onOpenBindRoute,
  onGoToDiscover,
}: Props = $props()

const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')

let busyJobAction = $state<string | null>(null)
let cancelTarget = $state<LiveDownloadJob | null>(null)
let cancelDialogOpen = $state(false)
let cancelling = $state(false)

const sortedJobs = $derived.by(() => {
  const rank = (status: LiveDownloadJob['status']): number => {
    if (status === 'running') return 0
    if (status === 'queued') return 1
    if (status === 'paused') return 2
    if (status === 'failed') return 3
    if (status === 'completed') return 4
    return 5
  }
  return [...jobs].sort((a, b) => {
    const r = rank(a.status) - rank(b.status)
    if (r !== 0) return r
    return b.updated_at - a.updated_at
  })
})

function extractSourceLabel(job: LiveDownloadJob): string | null {
  const spec = job.request_spec_json
  if (!spec || typeof spec !== 'object') return null
  const meta = spec.source_metadata
  if (meta && typeof meta === 'object') {
    const mObj = meta as Record<string, unknown>
    const repo = typeof mObj.source_repo === 'string' ? mObj.source_repo.trim() : ''
    const rev = typeof mObj.source_revision === 'string' ? mObj.source_revision.trim() : ''
    if (repo) return rev ? `${repo}@${rev}` : repo
  }
  return null
}

function findInstalledForJob(job: LiveDownloadJob): WorkerModelInventoryItem | null {
  return (
    installedModels.find((item) => item.engine_id === job.engine_id && item.model_id === job.worker_model_id) ?? null
  )
}

const client = useQueryClient()
const locked = workerWriteGuard(client, 'worker-downloads')
const verifying = $derived(locked(worker.id))
let activeJob: string | null = null
let disposed = false
onDestroy(() => {
  disposed = true
})
function closeCancel() {
  cancelTarget = null
  cancelDialogOpen = false
}
export function downloadFinished(jobId: string) {
  if (cancelTarget?.id === jobId) closeCancel()
  if (activeJob === jobId) activeJob = null
}

// 其他任务的终帧也会触发整页回读；本任务可能在自己的终帧到达前就已结束。
$effect(() => {
  const target = cancelTarget
  if (!target) return
  const latest = jobs.find((job) => job.id === target.id && job.worker_id === target.worker_id)
  if (latest && !isActiveDownloadStatus(latest.status) && latest.status !== target.status) {
    downloadFinished(target.id)
  }
})

async function runJobControl(job: LiveDownloadJob, action: 'pause' | 'resume' | 'retry' | 'cancel') {
  if (busyJobAction || verifying) return
  const id = job.id
  if (action !== 'cancel') closeCancel()
  activeJob = id
  busyJobAction = `${id}:${action}`
  cancelling = action === 'cancel'
  try {
    await runWorkerWrite(client, 'worker-downloads', worker.id, async () => {
      await admin.workers.downloads[action](worker.id, id)
      if (disposed || activeJob !== id) return
      closeCancel()
      const message = {
        pause: m.workers_downloads_paused_toast,
        resume: m.workers_downloads_resumed_toast,
        retry: m.workers_downloads_retried_toast,
        cancel: m.workers_downloads_cancelled_toast,
      }[action]
      toast.success(message({ model: job.worker_model_id }))
    })
  } catch (error) {
    if (disposed || activeJob !== id) return
    if (needsVerification(error)) closeCancel()
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    activeJob = null
    busyJobAction = null
    cancelling = false
  }
}
function askCancel(job: LiveDownloadJob) {
  if (verifying || busyJobAction) return
  cancelTarget = job
  cancelDialogOpen = true
}
</script>

<div class="flex flex-col gap-4" data-slot="worker-models-downloads-tab">
  <!-- Toolbar -->
  <div class="flex flex-wrap items-center justify-between gap-2">
    <p class="text-xs text-muted-foreground">{m.workers_downloads_queue_hint()}</p>
    <div class="flex flex-wrap items-center gap-2">
      <Button type="button" variant="outline" size="sm" onclick={onOpenDownloadSettings}>
        <Settings2Icon data-icon="inline-start" />{m.workers_download_settings_action()}
      </Button>
      <Button type="button" variant="outline" size="sm" disabled={isFetching} onclick={() => void onRefetch()}>
        {#if isFetching}
          <Spinner data-icon="inline-start" />
        {:else}
          <RefreshCwIcon data-icon="inline-start" />
        {/if}
        {m.common_refresh()}
      </Button>
    </div>
  </div>

  {#if isPending}
    <div class="flex flex-col gap-3 border-y py-4">
      <Skeleton class="h-16 w-full" />
      <Skeleton class="h-16 w-full" />
    </div>
  {:else if isError}
    <RequestFailure
      title={m.workers_downloads_load_failed()}
      message={localizeBackendErrorMessage(error)}
      retry={onRefetch}
      retrying={isFetching} />
  {:else if sortedJobs.length === 0}
    <div class="flex flex-col items-start gap-3 border-y py-8">
      <p class="text-sm font-medium text-foreground">{m.workers_downloads_empty_title()}</p>
      <p class="text-xs text-muted-foreground">{m.workers_downloads_empty_desc()}</p>
      <Button type="button" variant="outline" size="sm" onclick={onGoToDiscover}>
        {m.workers_models_go_discover_action()}
      </Button>
    </div>
  {:else}
    <div class="divide-y divide-border border-y">
      {#each sortedJobs as job (job.id)}
        {@const statusMeta = downloadStatusPresentation(job.status)}
        {@const pct = downloadProgressPercent(job.downloaded_bytes, job.total_bytes)}
        {@const stageText = downloadStageLabel(job.stage)}
        {@const sourceLabel = extractSourceLabel(job)}
        {@const installedMatch = job.status === 'completed' ? findInstalledForJob(job) : null}
        {@const isActive = job.status === 'queued' || job.status === 'running'}

        <article class="flex flex-col gap-3 py-4" data-download-job-id={job.id}>
          <div class="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
            <div class="min-w-0 flex-1 space-y-1">
              <div class="flex flex-wrap items-center gap-2">
                <h3 class="text-sm font-semibold text-foreground">{job.worker_model_id}</h3>
                <Badge variant="outline" size="compact" class="font-technical">{job.engine_id}</Badge>
                <StatusIndicator compact tone={statusMeta.tone} label={statusMeta.label} />
                {#if isActive && stageText}
                  <Badge variant="secondary" size="compact">{stageText}</Badge>
                {/if}
              </div>

              <div class="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted-foreground">
                {#if sourceLabel}
                  <TechnicalValue value={sourceLabel} />
                {/if}
                <span class="font-technical tabular-nums">
                  {#if job.total_bytes > 0}
                    {formatBytes(job.downloaded_bytes)} / {formatBytes(job.total_bytes)}
                    {#if pct != null}
                      ({pct}%){/if}
                  {:else}
                    {formatBytes(job.downloaded_bytes)}
                  {/if}
                </span>
                {#if job.status === 'running' && job.bytes_per_sec && job.bytes_per_sec > 0}
                  <span class="font-technical tabular-nums">{formatBytes(job.bytes_per_sec)}/s</span>
                {/if}
                {#if job.selected_mirror}
                  <span class="font-technical truncate">{job.selected_mirror}</span>
                {/if}
                {#if job.current_file}
                  <span class="font-technical truncate">{job.current_file}</span>
                {/if}
              </div>
            </div>

            <!-- Lifecycle buttons -->
            <div class="flex flex-wrap items-center gap-1.5">
              {#if job.status === 'queued' || job.status === 'running'}
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  disabled={verifying || !isOnline || busyJobAction !== null}
                  onclick={() => void runJobControl(job, 'pause')}>
                  {#if busyJobAction === `${job.id}:pause`}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <PauseIcon data-icon="inline-start" />
                  {/if}
                  {m.workers_downloads_action_pause()}
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  class="text-destructive hover:text-destructive"
                  disabled={!isOnline || busyJobAction !== null}
                  onclick={() => askCancel(job)}>
                  <XIcon data-icon="inline-start" />{m.workers_downloads_action_cancel()}
                </Button>
              {:else if job.status === 'paused'}
                <Button
                  type="button"
                  variant="default"
                  size="xs"
                  disabled={verifying || !isOnline || busyJobAction !== null}
                  onclick={() => void runJobControl(job, 'resume')}>
                  {#if busyJobAction === `${job.id}:resume`}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <PlayIcon data-icon="inline-start" />
                  {/if}
                  {m.workers_downloads_action_resume()}
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  class="text-destructive hover:text-destructive"
                  disabled={!isOnline || busyJobAction !== null}
                  onclick={() => askCancel(job)}>
                  <XIcon data-icon="inline-start" />{m.workers_downloads_action_cancel()}
                </Button>
              {:else if job.status === 'failed'}
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  disabled={verifying || !isOnline || busyJobAction !== null}
                  onclick={() => void runJobControl(job, 'retry')}>
                  {#if busyJobAction === `${job.id}:retry`}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <RotateCwIcon data-icon="inline-start" />
                  {/if}
                  {m.workers_downloads_action_retry()}
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  class="text-destructive hover:text-destructive"
                  disabled={!isOnline || busyJobAction !== null}
                  onclick={() => askCancel(job)}>
                  <XIcon data-icon="inline-start" />{m.workers_downloads_action_cancel()}
                </Button>
              {:else if job.status === 'completed' && installedMatch}
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  disabled={!!workerBindingBlocker(worker, installedMatch)}
                  onclick={() => onOpenBindRoute(installedMatch)}>
                  {m.workers_models_action_bind()}
                </Button>
              {/if}
            </div>
          </div>

          {#if job.status === 'running' || job.status === 'queued' || job.status === 'paused'}
            <Progress value={pct} max={100} aria-label={`${job.worker_model_id} ${statusMeta.label}`} />
          {/if}

          {#if job.status === 'failed' && job.error_message}
            <div class="rounded-md border border-destructive/30 bg-destructive/5 px-3 py-2 text-xs">
              {#if job.engine_id === TEXT_ENGINE}
                <p>
                  {job.error_code === 'invalid_input'
                    ? m.workers_text_model_invalid()
                    : (textErrorHint(job.error_code) ?? '')}
                </p>
              {/if}
              <p class="font-medium text-destructive">{job.error_message}</p>
              <p class="mt-0.5 text-muted-foreground">{m.workers_downloads_failed_part_preserved()}</p>
            </div>
          {/if}
        </article>
      {/each}
    </div>
  {/if}
</div>

<!-- Cancel Download Confirmation AlertDialog -->
<AlertDialog.Root
  bind:open={
    () => cancelDialogOpen,
    (value) => {
      if (!value) closeCancel()
    }
  }
  pending={cancelling}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.workers_downloads_cancel_confirm_title({ model: cancelTarget?.worker_model_id ?? '' })}
      </AlertDialog.Title>
      <AlertDialog.Description>{m.workers_downloads_cancel_confirm_desc()}</AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={!cancelTarget || verifying}
        onclick={() => cancelTarget && void runJobControl(cancelTarget, 'cancel')}>
        {m.workers_downloads_action_cancel()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
