<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { getAbortSignal } from 'svelte'
import BookOpenIcon from '@lucide/svelte/icons/book-open'
import DownloadIcon from '@lucide/svelte/icons/download'
import LockIcon from '@lucide/svelte/icons/lock'
import SearchIcon from '@lucide/svelte/icons/search'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import type { HubKind, HubResolvedRepoView, WorkerDetailView } from '#lib/types/worker.js'
import {
  buildFilesFromHubSelection,
  buildHubWorkerModelId,
  downloadFileBlockMessage,
  hardwareFitPresentation,
  licenseClassPresentation,
  type ModelCardTarget,
} from '#lib/worker-models-workspace.js'
import { AUDIO_ENGINE, TEXT_ENGINE } from '#lib/worker-text.js'
import WorkerEnginePicker from './worker-engine-picker.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let {
  worker,
  enqueueing,
  onOpenModelCard,
  onDownloadHubSelection,
  onOpenHubCredentials,
}: {
  enqueueing: boolean
  worker: WorkerDetailView
  onOpenModelCard: (target: ModelCardTarget) => void
  onDownloadHubSelection: (
    resolved: HubResolvedRepoView,
    filenames: string[],
    workerModelId: string,
    engineId: string,
  ) => void
  onOpenHubCredentials: () => void
} = $props()
const workerId = $derived(worker.id)
const isOnline = $derived(worker.connection_state === 'online' && worker.admin_state !== 'revoked')
let hubKind = $state<HubKind>('modelscope')
let hubRepoId = $state('')
let hubRevision = $state('')
let engineId = $state<string>(AUDIO_ENGINE)
let hubEndpointBaseUrl = $state('')
let hubDelegateToWorker = $state(false)
const hubKindOptions: SegmentedControlOption<HubKind>[] = [
  { value: 'modelscope', label: 'ModelScope' },
  { value: 'huggingface', label: 'Hugging Face' },
]

// Each change, even A → B → A, owns a new result, error and pending state.
class Resolution {
  resolving = $state(false)
  repos = $state.raw<HubResolvedRepoView[]>([])
  error = $state('')
}
const request = $derived.by(() => {
  const term = hubRepoId.trim()
  return {
    workerId,
    signal: getAbortSignal(),
    resolution: new Resolution(),
    payload: {
      hub: hubKind,
      engine_id: engineId,
      ...(term.includes('/') && !term.includes(' ') ? { repo_id: term } : { query: term }),
      revision: hubRevision.trim() || undefined,
      endpoint_base_url: hubEndpointBaseUrl.trim() || undefined,
      delegate_to_worker: hubDelegateToWorker,
    },
  }
})
const hubResolving = $derived(request.resolution.resolving)
const hubError = $derived(request.resolution.error)
const hubRepos = $derived(request.resolution.repos)
let hubResolved = $derived<HubResolvedRepoView | undefined>(hubRepos[0])
let hubSelectedFiles = $derived.by<Record<string, boolean>>(() => {
  const repo = hubResolved
  if (!repo) return {}
  const candidates = repo.variants.filter((v) => buildFilesFromHubSelection(repo, [v.filename]).ok)
  const preferred =
    candidates.find((v) => v.hardware_fit.tier === 'recommended') ??
    candidates.find((v) => v.hardware_fit.tier === 'compatible') ??
    candidates[0]
  return preferred ? { [preferred.filename]: true } : {}
})
const selectedVariants = $derived(hubResolved?.variants.filter((v) => hubSelectedFiles[v.filename] === true) ?? [])
const selectedHubFilenames = $derived(selectedVariants.map((v) => v.filename))
const selectedHubTotalBytes = $derived(selectedVariants.reduce((total, v) => total + v.size_bytes, 0))
const selectedHubFilesResult = $derived(
  hubResolved ? buildFilesFromHubSelection(hubResolved, selectedHubFilenames) : null,
)
const suggestedId = $derived(
  hubResolved ? buildHubWorkerModelId(hubResolved.hub, hubResolved.repo_id, selectedHubFilenames) : '',
)
let customId = $derived.by<string | undefined>(() => {
  void hubResolved
  return undefined
})

async function handleHubResolve(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (!hubRepoId.trim() || hubResolving) return
  const { workerId, payload, resolution, signal } = request
  resolution.resolving = true
  resolution.error = ''
  resolution.repos = []
  try {
    const response = await admin.workers.models.hubResolve(workerId, payload, signal)
    if (!signal.aborted) resolution.repos = response.repos
  } catch (error) {
    if (!signal.aborted) resolution.error = localizeBackendErrorMessage(error)
  } finally {
    resolution.resolving = false
  }
}

function triggerHubDownload(): void {
  if (!hubResolved || !selectedHubFilesResult?.ok) return
  onDownloadHubSelection(hubResolved, selectedHubFilenames, customId?.trim() || suggestedId, engineId)
}
</script>

<div class="flex min-w-0 flex-col gap-4">
  {#if !isOnline}
    <p class="text-xs text-muted-foreground">{m.workers_comp_disabled_offline()}</p>
  {/if}
  <form
    class="flex flex-col gap-4 rounded-lg border border-border bg-card/50 p-4"
    data-slot="hub-resolve-form"
    onsubmit={handleHubResolve}>
    <div class="flex flex-wrap items-center justify-between gap-3">
      <SegmentedControl
        options={hubKindOptions}
        value={hubKind}
        ariaLabel={m.workers_hub_select_aria()}
        onValueChange={(val: HubKind) => {
          hubKind = val
        }} />

      <label class="flex cursor-pointer items-center gap-2 text-xs text-foreground">
        <Checkbox bind:checked={hubDelegateToWorker} />
        <span>{m.workers_hub_delegate_to_worker()}</span>
      </label>
    </div>

    <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
      <Field.Field class="sm:col-span-2">
        <Field.Label for="hub-repo-id">{m.workers_hub_repo_label()}</Field.Label>
        <Input
          id="hub-repo-id"
          class="font-technical text-xs"
          bind:value={hubRepoId}
          placeholder={engineId === TEXT_ENGINE ? 'org/model-GGUF' : 'audio-cpp/audio.cpp-gguf'} />
      </Field.Field>

      <Field.Field>
        <Field.Label for="hub-revision">{m.workers_hub_revision_label()}</Field.Label>
        <Input id="hub-revision" class="font-technical text-xs" bind:value={hubRevision} placeholder="main" />
      </Field.Field>

      <WorkerEnginePicker {worker} value={engineId} onValueChange={(value: string) => (engineId = value)} />
    </div>

    <div class="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
      <Field.Field class="flex-1 sm:max-w-md">
        <Field.Label for="hub-endpoint-base">{m.workers_hub_endpoint_label()}</Field.Label>
        <Input
          id="hub-endpoint-base"
          class="font-technical text-xs"
          bind:value={hubEndpointBaseUrl}
          placeholder="https://hf-mirror.com" />
      </Field.Field>

      <Button type="submit" size="sm" disabled={hubResolving || !hubRepoId.trim()}>
        {#if hubResolving}
          <Spinner data-icon="inline-start" />
        {:else}
          <SearchIcon data-icon="inline-start" />
        {/if}
        {m.workers_hub_resolve_action()}
      </Button>
    </div>
  </form>

  {#if hubError}
    <p class="text-sm text-destructive" role="alert">{hubError}</p>
  {/if}

  {#if hubRepos.length > 1}
    <div class="flex flex-wrap items-center gap-2">
      {#each hubRepos as repo (repo.repo_id)}
        <Button
          type="button"
          variant={hubResolved?.repo_id === repo.repo_id ? 'default' : 'outline'}
          size="xs"
          class="font-technical text-xs"
          aria-pressed={hubResolved === repo}
          onclick={() => (hubResolved = repo)}>
          {repo.repo_id}
        </Button>
      {/each}
    </div>
  {/if}

  {#if hubResolved}
    {@const repo = hubResolved}
    {@const resolvedLic = licenseClassPresentation(repo.license_class)}
    <section class="flex flex-col gap-4 rounded-lg border border-border bg-card p-4" data-slot="hub-resolved-repo">
      <div class="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div class="min-w-0 flex-1 space-y-1.5">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-sm font-semibold text-foreground wrap-anywhere">{hubResolved.repo_id}</h3>
            {#if hubResolved.revision}
              <Badge variant="outline" size="compact" class="font-technical">{hubResolved.revision}</Badge>
            {/if}
            <Badge variant={resolvedLic.tone === 'warning' ? 'warning' : 'secondary'} size="compact">
              {hubResolved.license_id || resolvedLic.label}
            </Badge>
            {#if hubResolved.gated}
              <Badge variant="warning" size="compact">
                <LockIcon class="size-3" />{m.workers_license_gated_badge()}
              </Badge>
            {/if}
          </div>

          {#if hubResolved.gated && !hubResolved.gated_token_configured}
            <div class="flex flex-wrap items-center gap-2 text-xs text-warning">
              <span>{m.workers_license_gated_missing_note()}</span>
              <Button type="button" variant="outline" size="xs" onclick={onOpenHubCredentials}>
                {m.workers_license_configure_token()}
              </Button>
            </div>
          {/if}
        </div>

        <Button
          type="button"
          variant="outline"
          size="sm"
          onclick={() =>
            onOpenModelCard({
              hub: repo.hub,
              repo_id: repo.repo_id,
              revision: repo.revision,
              engine_id: engineId,
              endpoint_base_url: hubEndpointBaseUrl.trim() || undefined,
              delegate_to_worker: hubDelegateToWorker,
              display_name: repo.repo_id,
            })}>
          <BookOpenIcon data-icon="inline-start" />{m.workers_models_action_card()}
        </Button>
      </div>

      {#if hubResolved.variants.length === 0}
        <p class="text-xs text-muted-foreground">{m.workers_hub_no_compatible_files()}</p>
      {:else}
        <div class="flex flex-col gap-3">
          <Field.Field class="max-w-md">
            <Field.Label for="hub-worker-model-id">{m.workers_import_model_id_label()}</Field.Label>
            <Input
              id="hub-worker-model-id"
              class="font-technical text-xs"
              bind:value={() => customId ?? suggestedId, (value: string) => (customId = value)} />
          </Field.Field>

          {#if engineId === TEXT_ENGINE}
            <p class="text-xs text-muted-foreground">{m.workers_text_select_one()}</p>
          {/if}
          <div class="divide-y divide-border rounded-lg border border-border">
            {#each hubResolved.variants as variant, variantIdx (variant.filename)}
              {@const varFit = hardwareFitPresentation(variant.hardware_fit.tier)}
              {@const varFiles = buildFilesFromHubSelection(hubResolved, [variant.filename])}
              {@const variantCheckboxId = `hub-variant-${variantIdx}`}
              <div class="flex flex-wrap items-center justify-between gap-3 px-3 py-2.5 hover:bg-muted/30">
                <div class="flex min-w-0 flex-1 items-start gap-2.5">
                  <Checkbox
                    id={variantCheckboxId}
                    checked={Boolean(hubSelectedFiles[variant.filename])}
                    disabled={!varFiles.ok}
                    onCheckedChange={(checked: boolean | 'indeterminate') =>
                      (hubSelectedFiles =
                        engineId === TEXT_ENGINE
                          ? { [variant.filename]: checked === true }
                          : { ...hubSelectedFiles, [variant.filename]: checked === true })}
                    class="mt-0.5" />
                  <label
                    for={variantCheckboxId}
                    class={[
                      'flex min-w-0 flex-1 flex-col gap-0.5',
                      varFiles.ok ? 'cursor-pointer' : 'cursor-not-allowed',
                    ]}>
                    <div class="flex flex-wrap items-center gap-2">
                      <span class="font-technical text-xs font-medium text-foreground wrap-anywhere">
                        {variant.filename}
                      </span>
                      {#if varFit.tier === 'recommended' || varFit.tier === 'insufficient_memory'}
                        <StatusIndicator compact tone={varFit.tone} label={varFit.label} />
                      {:else}
                        <Badge variant={varFit.tier === 'compatible' ? 'secondary' : 'outline'} size="compact">
                          {varFit.label}
                        </Badge>
                      {/if}
                    </div>
                    <p class="font-technical text-[11px] text-muted-foreground tabular-nums">
                      {formatBytes(variant.size_bytes)} · {m.workers_card_est_vram_short({
                        bytes: formatBytes(variant.hardware_fit.estimated_vram_bytes),
                      })}
                      {#if variant.checksum}
                        · {variant.checksum.kind}
                      {/if}
                    </p>
                    {#if !varFiles.ok}
                      <p class="text-xs text-muted-foreground">{downloadFileBlockMessage(varFiles.reason)}</p>
                    {/if}
                  </label>
                </div>
              </div>
            {/each}
          </div>

          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="font-technical text-xs text-muted-foreground tabular-nums">
              {m.workers_hub_selected_summary({
                count: selectedHubFilenames.length,
                bytes: formatBytes(selectedHubTotalBytes),
              })}
            </span>
            <Button
              type="button"
              size="sm"
              disabled={enqueueing || !isOnline || !selectedHubFilesResult?.ok}
              onclick={triggerHubDownload}>
              <DownloadIcon data-icon="inline-start" />{m.workers_hub_download_selected()}
            </Button>
          </div>
        </div>
      {/if}
    </section>
  {/if}
</div>
