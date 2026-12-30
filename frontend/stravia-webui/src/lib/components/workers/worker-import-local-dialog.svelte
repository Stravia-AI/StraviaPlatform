<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import FileIcon from '@lucide/svelte/icons/file'
import FolderOpenIcon from '@lucide/svelte/icons/folder-open'
import FolderSearchIcon from '@lucide/svelte/icons/folder-search'
import ImportIcon from '@lucide/svelte/icons/import'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'

import { admin, runWorkerWrite, workerWriteGuard } from '#lib/admin-client.js'
import TechnicalDetails from '#lib/components/technical-details.svelte'
import { backendErrorDetail, extractBackendErrorCode, localizeBackendErrorMessage } from '#lib/backend-error.js'
import { isDesktopWorkerAvailable, pickDesktopWorkerPath } from '#lib/desktop-worker.js'
import { formatDesktopWorkerError } from '#lib/desktop-worker-presentation.js'
import { formatBytes } from '#lib/format.js'
import {
  AUDIO_ENGINE,
  TEXT_ENGINE,
  supportsTextRetrieval,
  textCapabilityLabels,
  textErrorHint,
} from '#lib/worker-text.js'
import WorkerEnginePicker from './worker-engine-picker.svelte'
import type { LocalModelCandidate, WorkerDetailView } from '#lib/types/worker.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open?: boolean
  worker: WorkerDetailView
  onImported?: () => void
}

let { open = $bindable(false), worker, onImported }: Props = $props()

const queryClient = useQueryClient()
const modelLocked = workerWriteGuard(queryClient, 'worker-models')
const verifying = $derived(modelLocked(worker.id))
const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')
const canPickLocalPath = $derived(isDesktopWorkerAvailable() && worker.deployment_mode === 'managed_sidecar')

interface CandidateDraft {
  candidate: LocalModelCandidate
  selected: boolean
  modelId: string
}

let pathInput = $state('')
let engineIdInput = $state<string>(AUDIO_ENGINE)
const engineAvailable = $derived(engineIdInput !== TEXT_ENGINE || supportsTextRetrieval(worker))
let copyIntoPool = $state(true)
let pickingMode = $state<'directory' | 'file' | null>(null)
let probing = $state(false)
let importing = $state(false)
interface ImportIssue {
  summary: string
  rawDetail?: string
}

let probeError = $state<ImportIssue>()
let importError = $state<ImportIssue>()
let probedOnce = $state(false)
let candidateDrafts = $state<CandidateDraft[]>([])

const selectedDrafts = $derived(candidateDrafts.filter((d) => d.selected))

function clearProbe(): void {
  probeError = undefined
  importError = undefined
  probedOnce = false
  candidateDrafts = []
}

function resetState(): void {
  pathInput = ''
  engineIdInput = AUDIO_ENGINE
  copyIntoPool = true
  clearProbe()
}

function changePath(path: string): void {
  pathInput = path
  clearProbe()
}

function handleOpenChange(nextOpen: boolean): void {
  if (probing || importing || pickingMode) return
  open = nextOpen
  if (!nextOpen) resetState()
}

async function handlePickPath(mode: 'directory' | 'file'): Promise<void> {
  if (!canPickLocalPath || pickingMode || probing || importing) return
  pickingMode = mode
  probeError = undefined
  importError = undefined
  try {
    const picked = await pickDesktopWorkerPath({
      mode,
      title: mode === 'directory' ? m.workers_import_pick_folder_title() : m.workers_import_pick_file_title(),
    })
    if (picked) {
      changePath(picked)
    }
  } catch (error) {
    const { message, rawDetail } = formatDesktopWorkerError(error)
    probeError = { summary: message, rawDetail: rawDetail ?? undefined }
  } finally {
    pickingMode = null
  }
}

class LocalImportError extends Error {}

function localModelError(error: unknown): ImportIssue {
  const code = extractBackendErrorCode(error)
  const hint =
    engineIdInput === TEXT_ENGINE
      ? code === 'invalid_input'
        ? m.workers_text_model_invalid()
        : textErrorHint(code)
      : undefined
  return { summary: hint ?? localizeBackendErrorMessage(error), rawDetail: backendErrorDetail(error) }
}

async function handleProbe(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  const trimmed = pathInput.trim()
  if (!trimmed || probing || importing || !engineAvailable || !isOnline) return

  probing = true
  clearProbe()
  try {
    const resp = await admin.workers.models.probeLocal(worker.id, { path: trimmed, engine_id: engineIdInput })
    if (resp.error) {
      probeError = localModelError(resp.error)
    } else if (resp.candidates.some((candidate) => candidate.engine_id !== engineIdInput)) {
      probeError = { summary: m.route_purpose_mismatch() }
    } else {
      candidateDrafts = resp.candidates.map((candidate) => ({
        candidate,
        selected: true,
        modelId: candidate.suggested_model_id,
      }))
    }
    probedOnce = true
  } catch (error) {
    probeError = localModelError(error)
    candidateDrafts = []
  } finally {
    probing = false
  }
}

async function handleImport(): Promise<void> {
  if (verifying || importing || probing || !engineAvailable || !isOnline || selectedDrafts.length === 0) return
  for (const draft of selectedDrafts) {
    if (!draft.modelId.trim()) {
      importError = { summary: m.workers_import_model_id_required() }
      return
    }
  }

  importing = true
  importError = undefined
  let importedCount = 0
  try {
    await runWorkerWrite(queryClient, 'worker-models', worker.id, async () => {
      for (const draft of selectedDrafts) {
        const resp = await admin.workers.models.importLocal(worker.id, {
          engine_id: draft.candidate.engine_id,
          worker_model_id: draft.modelId.trim(),
          source_paths: draft.candidate.files,
          copy_into_pool: copyIntoPool,
        })
        if (resp.error) {
          throw new LocalImportError('Local import failed', { cause: resp.error })
        }
        draft.selected = false
        importedCount += 1
      }
    })
    void queryClient.invalidateQueries({ queryKey: ['worker', worker.id] })
    toast.success(m.workers_import_success({ count: importedCount }))
    open = false
    resetState()
    onImported?.()
  } catch (error) {
    importError = localModelError(error instanceof LocalImportError ? error.cause : error)
    if (importedCount > 0 && !verifying) {
      await queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] })
    }
  } finally {
    importing = false
  }
}
</script>

<Dialog.Root {open} onOpenChange={handleOpenChange}>
  <Dialog.Content
    data-slot="worker-import-local-dialog"
    class="max-w-[calc(100%-2rem)]! sm:max-w-xl! shadow-popover"
    showCloseButton={!probing && !importing}>
    <Dialog.Header>
      {#if verifying && !importing}<Button
          type="button"
          variant="outline"
          onclick={() => queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] })}>
          {m.workers_switch_refresh()}
        </Button>{/if}
      <Dialog.Title>{m.workers_import_dialog_title()}</Dialog.Title>
      <Dialog.Description>{m.workers_import_dialog_desc()}</Dialog.Description>
    </Dialog.Header>

    {#if !isOnline}
      <p class="text-xs text-muted-foreground">{m.workers_comp_disabled_offline()}</p>
    {/if}

    <form class="flex flex-col gap-3" onsubmit={handleProbe}>
      <Field.Group class="grid grid-cols-1 gap-3 sm:grid-cols-[1fr_auto]">
        <Field.Field>
          <Field.Label for="worker-import-path">{m.workers_import_path_label()}</Field.Label>
          {#if canPickLocalPath}
            <div class="flex items-center gap-1.5" data-slot="worker-import-path-picker">
              <Input
                id="worker-import-path"
                class="min-w-0 flex-1 font-technical text-xs"
                disabled={!isOnline || probing || importing || pickingMode !== null}
                bind:value={() => pathInput, changePath}
                placeholder="/models/model.gguf" />
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={!isOnline || probing || importing || pickingMode !== null}
                onclick={() => void handlePickPath('directory')}>
                {#if pickingMode === 'directory'}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <FolderOpenIcon data-icon="inline-start" />
                {/if}
                {m.workers_import_browse_folder()}
              </Button>
              <Button
                type="button"
                variant="outline"
                size="icon-sm"
                title={m.workers_import_pick_file_label()}
                aria-label={m.workers_import_pick_file_label()}
                disabled={!isOnline || probing || importing || pickingMode !== null}
                onclick={() => void handlePickPath('file')}>
                {#if pickingMode === 'file'}
                  <Spinner />
                {:else}
                  <FileIcon />
                {/if}
              </Button>
            </div>
          {:else}
            <Input
              id="worker-import-path"
              class="font-technical text-xs"
              disabled={!isOnline || probing || importing}
              bind:value={() => pathInput, changePath}
              placeholder="/models/model.gguf" />
          {/if}
        </Field.Field>
        <WorkerEnginePicker
          {worker}
          value={engineIdInput}
          disabled={!isOnline || probing || importing || pickingMode !== null}
          onValueChange={(value: string) => {
            engineIdInput = value
            clearProbe()
          }} />
      </Field.Group>

      <div class="flex items-center justify-end">
        <Button
          type="submit"
          variant="outline"
          size="sm"
          disabled={!isOnline || !engineAvailable || probing || importing || !pathInput.trim()}>
          {#if probing}
            <Spinner data-icon="inline-start" />
          {:else}
            <FolderSearchIcon data-icon="inline-start" />
          {/if}
          {m.workers_import_probe_action()}
        </Button>
      </div>
    </form>

    {#if probeError}
      <p class="text-sm text-destructive" role="alert">{probeError.summary}</p>
      <TechnicalDetails summary={probeError.summary} detail={probeError.rawDetail} />
    {/if}

    {#if engineAvailable && probedOnce && !probing && !probeError}
      {#if candidateDrafts.length === 0}
        <div class="rounded-lg border border-dashed px-4 py-6 text-center text-xs text-muted-foreground">
          {engineIdInput === TEXT_ENGINE ? m.workers_text_model_invalid() : m.workers_import_no_candidates()}
        </div>
      {:else}
        <div class="flex flex-col gap-3" data-slot="worker-import-candidates">
          <div class="flex items-center justify-between gap-2 text-xs text-muted-foreground">
            <span>{m.workers_import_candidates_found({ count: candidateDrafts.length })}</span>
          </div>

          <div class="max-h-64 divide-y divide-border overflow-y-auto rounded-lg border border-border">
            {#each candidateDrafts as draft, idx (`${draft.candidate.engine_id}:${draft.candidate.suggested_model_id}:${idx}`)}
              <div class="flex flex-col gap-2 p-3">
                <div class="flex items-start gap-2.5">
                  <Checkbox
                    bind:checked={draft.selected}
                    disabled={importing}
                    aria-label={draft.candidate.suggested_model_id}
                    class="mt-1" />
                  <div class="min-w-0 flex-1 space-y-2">
                    <div class="flex flex-wrap items-center justify-between gap-2">
                      <Badge size="compact" variant="outline" class="font-technical">{draft.candidate.engine_id}</Badge>
                      <span class="font-technical text-xs text-muted-foreground tabular-nums">
                        {formatBytes(draft.candidate.total_bytes)}
                      </span>
                    </div>
                    <Input
                      class="font-technical text-xs"
                      aria-label={m.workers_import_model_id_label()}
                      disabled={importing || !draft.selected}
                      bind:value={draft.modelId} />
                    {#if draft.candidate.capabilities}
                      <div class="flex flex-wrap gap-1">
                        {#each textCapabilityLabels(draft.candidate.capabilities) as label (label)}
                          <Badge size="compact" variant="outline">{label}</Badge>
                        {/each}
                      </div>
                    {/if}
                    <ul class="space-y-0.5 font-technical text-[11px] text-muted-foreground">
                      {#each draft.candidate.files as file (file)}
                        <li class="truncate">{file}</li>
                      {/each}
                    </ul>
                    {#if draft.candidate.warnings.length > 0}
                      <div class="flex flex-col gap-1 text-xs text-warning">
                        {#each draft.candidate.warnings as warning (warning)}
                          <p class="flex items-center gap-1.5">
                            <TriangleAlertIcon class="size-3.5 shrink-0" />
                            <span>{warning}</span>
                          </p>
                        {/each}
                      </div>
                    {/if}
                  </div>
                </div>
              </div>
            {/each}
          </div>

          <label class="flex cursor-pointer items-center gap-2 text-xs text-foreground">
            <Checkbox bind:checked={copyIntoPool} disabled={importing} />
            <span>{m.workers_import_copy_into_pool()}</span>
          </label>
        </div>
      {/if}
    {/if}

    {#if importError}
      <p class="text-sm text-destructive" role="alert">{importError.summary}</p>
      <TechnicalDetails summary={importError.summary} detail={importError.rawDetail} />
    {/if}

    <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
      <Button type="button" variant="outline" disabled={probing || importing} onclick={() => handleOpenChange(false)}>
        {m.common_cancel()}
      </Button>
      <Button
        type="button"
        disabled={verifying || !isOnline || !engineAvailable || probing || importing || selectedDrafts.length === 0}
        onclick={() => void handleImport()}>
        {#if importing}
          <Spinner data-icon="inline-start" />
        {:else}
          <ImportIcon data-icon="inline-start" />
        {/if}
        {m.workers_import_submit_action({ count: selectedDrafts.length })}
      </Button>
    </Dialog.Footer>
  </Dialog.Content>
</Dialog.Root>
