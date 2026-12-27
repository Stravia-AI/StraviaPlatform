<script lang="ts">
import { needsVerification } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { toast } from 'svelte-sonner'

import { admin, runWorkerWrite, workerWriteGuard } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftBaseline } from '#lib/draft-guard.svelte.js'
import { formatLogTime } from '#lib/format.js'
import type { MirrorPreference, WorkerDownloadSettings } from '#lib/types/worker.js'
import { bytesPerSecToMibInput, mibToBytesPerSec } from '#lib/workers.js'
import FormSheet from '#lib/components/form-sheet.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SecretInput from '#lib/components/secret-input.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  open?: boolean
}

let { open = $bindable(false) }: Props = $props()

const queryClient = useQueryClient()
let session = $state.raw<AbortController>()
$effect(() => {
  if (!open) return
  const current = new AbortController()
  session = current
  return () => current.abort()
})
const downloadLocked = workerWriteGuard(queryClient, 'worker-download-settings')
const settingsLocked = $derived(downloadLocked(''))
const hubLocked = workerWriteGuard(queryClient, 'worker-hub-credentials')

const downloadSettingsQuery = createQuery(() => ({
  queryKey: ['worker-download-settings'],
  queryFn: admin.workers.downloadSettings.get,
  enabled: open,
}))

const hubCredentialsQuery = createQuery(() => ({
  queryKey: ['worker-hub-credentials'],
  queryFn: admin.workers.hubCredentials.get,
  enabled: open,
}))

interface DownloadForm {
  mirrorPreference: MirrorPreference
  hfMirrorsText: string
  shardConcurrency: string
  rateLimitMib: string
}

function formFromSettings(settings: WorkerDownloadSettings | undefined): DownloadForm {
  return {
    mirrorPreference: settings?.mirror_preference ?? 'auto',
    hfMirrorsText: (settings?.hf_mirrors ?? []).join('\n'),
    shardConcurrency: settings?.shard_concurrency != null ? String(settings.shard_concurrency) : '4',
    rateLimitMib: bytesPerSecToMibInput(settings?.max_download_bytes_per_sec),
  }
}

let form = $state<DownloadForm>(formFromSettings(undefined))
let hydrated = $state(false)
let savingSettings = $state(false)
let settingsError = $state('')

let hfTokenInput = $state('')
let msTokenInput = $state('')
let savingHub = $state<'huggingface' | 'modelscope' | null>(null)
let deletingHub = $state<'huggingface' | 'modelscope' | null>(null)
let deleteConfirmHub = $state<'huggingface' | 'modelscope' | null>(null)

const baseline = new DraftBaseline(() => form)
const busy = $derived(savingSettings || savingHub !== null || deletingHub !== null)
const dirty = $derived(hydrated && baseline.dirty)

const mirrorOptions: SegmentedControlOption<MirrorPreference>[] = $derived([
  { value: 'auto', label: m.workers_download_mirror_auto() },
  { value: 'prefer_cn', label: m.workers_download_mirror_cn() },
  { value: 'prefer_global', label: m.workers_download_mirror_global() },
])

$effect(() => {
  if (!open) {
    hydrated = false
    savingSettings = false
    savingHub = null
    deletingHub = null
    deleteConfirmHub = null
    settingsError = ''
    hfTokenInput = ''
    msTokenInput = ''
    return
  }
  const loaded = downloadSettingsQuery.data
  if (loaded && !hydrated && !settingsLocked && !downloadSettingsQuery.isError) {
    form = formFromSettings(loaded)
    baseline.reset()
    hydrated = true
  }
})

const concurrencyIssue = $derived.by(() => {
  const raw = form.shardConcurrency.trim()
  if (!raw) return ''
  const n = Number(raw)
  return Number.isInteger(n) && n >= 1 && n <= 16 ? '' : m.workers_download_concurrency_invalid()
})

const rateLimitIssue = $derived.by(() => {
  const raw = form.rateLimitMib.trim()
  if (!raw) return ''
  return mibToBytesPerSec(raw) === null ? m.workers_download_rate_limit_invalid() : ''
})

async function saveDownloadSettings(): Promise<void> {
  const current = session
  if (!current || current.signal.aborted || settingsLocked || busy || !dirty || concurrencyIssue || rateLimitIssue)
    return

  savingSettings = true
  settingsError = ''
  try {
    const existing = downloadSettingsQuery.data
    const hfMirrors = form.hfMirrorsText
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean)
    const shardConcurrency = form.shardConcurrency.trim() ? Number(form.shardConcurrency.trim()) : null
    const maxDownloadBytesPerSec = mibToBytesPerSec(form.rateLimitMib)

    const verification = await runWorkerWrite(queryClient, 'worker-download-settings', '', () =>
      admin.workers.downloadSettings.update(
        {
          mirror_preference: form.mirrorPreference,
          hf_mirrors: hfMirrors,
          modelscope_repo_mappings: existing?.modelscope_repo_mappings ?? {},
          shard_concurrency: shardConcurrency,
          max_download_bytes_per_sec: maxDownloadBytesPerSec,
        },
        current.signal,
      ),
    )
    if (current.signal.aborted || !verification) return
    // 只由核实锁解除后的 GET 重建整份表单；回读失败时缓存仍是写前快照。
    hydrated = false
    if (verification === 'refreshed') toast.success(m.workers_download_settings_saved())
  } catch (error) {
    if (current.signal.aborted) return
    if (needsVerification(error)) hydrated = false
    settingsError = localizeBackendErrorMessage(error)
  } finally {
    if (!current.signal.aborted) savingSettings = false
  }
}

async function saveHubToken(hub: 'huggingface' | 'modelscope'): Promise<void> {
  const token = (hub === 'huggingface' ? hfTokenInput : msTokenInput).trim()
  const current = session
  if (!current || current.signal.aborted || !token || busy || hubLocked(hub)) return
  savingHub = hub
  try {
    await runWorkerWrite(queryClient, 'worker-hub-credentials', hub, () =>
      admin.workers.hubCredentials.put({ hub, token }, current.signal),
    )
    if (current.signal.aborted) return
    if (hub === 'huggingface') hfTokenInput = ''
    else msTokenInput = ''
    toast.success(m.workers_hub_credential_saved({ hub: hub === 'huggingface' ? 'Hugging Face' : 'ModelScope' }))
  } catch (error) {
    if (current.signal.aborted) return
    if (needsVerification(error)) {
      if (hub === 'huggingface') hfTokenInput = ''
      else msTokenInput = ''
    }
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    if (!current.signal.aborted) savingHub = null
  }
}

async function confirmDeleteHubToken(): Promise<void> {
  const hub = deleteConfirmHub
  const current = session
  if (!current || current.signal.aborted || !hub || busy || hubLocked(hub)) return
  deletingHub = hub
  try {
    await runWorkerWrite(queryClient, 'worker-hub-credentials', hub, () =>
      admin.workers.hubCredentials.delete(hub, current.signal),
    )
    if (current.signal.aborted) return
    deleteConfirmHub = null
    toast.success(m.workers_hub_credential_deleted({ hub: hub === 'huggingface' ? 'Hugging Face' : 'ModelScope' }))
  } catch (error) {
    if (current.signal.aborted) return
    if (needsVerification(error)) deleteConfirmHub = null
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    if (!current.signal.aborted) deletingHub = null
  }
}
</script>

<FormSheet
  bind:open
  width="40rem"
  title={m.workers_download_sheet_title()}
  draft={{ dirty: dirty || !!hfTokenInput || !!msTokenInput }}
  saving={busy}
  error={settingsError}
  cancelLabel={m.common_close()}
  submitLabel={m.workers_download_save_action()}
  submitDisabled={settingsLocked ||
    !dirty ||
    downloadSettingsQuery.isError ||
    Boolean(concurrencyIssue || rateLimitIssue)}
  onsubmit={saveDownloadSettings}>
  <div class="flex flex-col gap-8">
    <!-- Global Model Download Settings -->
    <SettingsSection id="worker-download-policy" title={m.workers_download_policy_section()}>
      {#if downloadSettingsQuery.isPending}
        <div class="flex flex-col gap-3 p-4">
          <Skeleton class="h-8 w-full" />
          <Skeleton class="h-20 w-full" />
          <Skeleton class="h-8 w-36" />
        </div>
      {:else if downloadSettingsQuery.isError}
        <div class="p-4">
          <RequestFailure
            title={m.workers_download_settings_load_failed()}
            message={localizeBackendErrorMessage(downloadSettingsQuery.error)}
            retry={() => downloadSettingsQuery.refetch()}
            retrying={downloadSettingsQuery.isFetching} />
        </div>
      {:else}
        <fieldset class="m-0 border-0 p-0" disabled={!hydrated || savingSettings || settingsLocked}>
          <SettingRow
            title={m.workers_download_mirror_preference()}
            hint={m.workers_download_mirror_preference_hint()}
            layout="auto">
            {#snippet children({ titleId })}
              <SegmentedControl
                options={mirrorOptions}
                value={form.mirrorPreference}
                ariaLabelledby={titleId}
                onValueChange={(value: MirrorPreference) => {
                  form.mirrorPreference = value
                }} />
            {/snippet}
          </SettingRow>

          <SettingRow
            title={m.workers_download_hf_mirrors()}
            labelFor="worker-dl-hf-mirrors"
            hint={m.workers_download_hf_mirrors_hint()}
            layout="stacked">
            <Textarea
              id="worker-dl-hf-mirrors"
              class="font-technical text-xs"
              rows={3}
              bind:value={form.hfMirrorsText}
              placeholder="https://hf-mirror.com" />
          </SettingRow>

          <SettingRow
            title={m.workers_download_shard_concurrency()}
            labelFor="worker-dl-concurrency"
            hint={m.workers_download_shard_concurrency_hint()}
            controlSize="number">
            <div class="flex w-full flex-col gap-1">
              <Input
                id="worker-dl-concurrency"
                aria-invalid={!!concurrencyIssue}
                aria-describedby={concurrencyIssue ? 'worker-dl-concurrency-error' : undefined}
                type="number"
                min="1"
                max="16"
                step="1"
                class="font-technical"
                bind:value={() => form.shardConcurrency, (value) => (form.shardConcurrency = String(value ?? ''))} />
              {#if concurrencyIssue}
                <p id="worker-dl-concurrency-error" role="alert" class="text-xs text-destructive">{concurrencyIssue}</p>
              {/if}
            </div>
          </SettingRow>

          <SettingRow
            title={m.workers_download_rate_limit()}
            labelFor="worker-dl-rate-limit"
            hint={m.workers_download_rate_limit_hint()}
            controlSize="number">
            <div class="flex w-full flex-col gap-1">
              <InputGroup.Root>
                <InputGroup.Input
                  id="worker-dl-rate-limit"
                  aria-invalid={!!rateLimitIssue}
                  aria-describedby={rateLimitIssue ? 'worker-dl-rateLimit-error' : undefined}
                  type="number"
                  min="0"
                  step="any"
                  class="font-technical"
                  placeholder={m.workers_unlimited()}
                  bind:value={() => form.rateLimitMib, (value) => (form.rateLimitMib = String(value ?? ''))} />
                <InputGroup.Addon align="inline-end">
                  <InputGroup.Text class="font-technical text-xs">MiB/s</InputGroup.Text>
                </InputGroup.Addon>
              </InputGroup.Root>
              {#if rateLimitIssue}
                <p id="worker-dl-rateLimit-error" role="alert" class="text-xs text-destructive">{rateLimitIssue}</p>
              {/if}
            </div>
          </SettingRow>
        </fieldset>
      {/if}
    </SettingsSection>

    <!-- Write-only Gated Hub Credentials -->
    <SettingsSection id="worker-hub-credentials" title={m.workers_hub_credentials_section()}>
      {#if hubCredentialsQuery.isPending}
        <div class="flex flex-col gap-3 p-4">
          <Skeleton class="h-14 w-full" />
          <Skeleton class="h-14 w-full" />
        </div>
      {:else if hubCredentialsQuery.isError}
        <div class="p-4">
          <RequestFailure
            title={m.workers_hub_credentials_load_failed()}
            message={localizeBackendErrorMessage(hubCredentialsQuery.error)}
            retry={() => hubCredentialsQuery.refetch()}
            retrying={hubCredentialsQuery.isFetching} />
        </div>
      {:else}
        {@const hf = hubCredentialsQuery.data?.huggingface}
        {@const ms = hubCredentialsQuery.data?.modelscope}

        <SettingRow
          title="Hugging Face"
          description={m.workers_hub_credentials_write_only_note()}
          labelFor="worker-hub-hf-token"
          layout="stacked">
          <div class="flex w-full flex-col gap-2.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-2">
                <StatusIndicator
                  compact
                  tone={hf?.configured ? 'healthy' : 'neutral'}
                  label={hf?.configured ? m.workers_hub_configured() : m.workers_hub_not_configured()} />
                {#if hf?.configured && hf.updated_at}
                  <span class="font-technical text-xs text-muted-foreground">
                    {formatLogTime(hf.updated_at)}
                  </span>
                {/if}
              </div>
              {#if hf?.configured}
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  class="text-destructive hover:text-destructive"
                  disabled={busy || hubLocked('huggingface')}
                  onclick={() => (deleteConfirmHub = 'huggingface')}>
                  <Trash2Icon data-icon="inline-start" />{m.common_remove()}
                </Button>
              {/if}
            </div>
            <div class="flex flex-wrap items-center gap-2">
              <div class="min-w-0 flex-1">
                <SecretInput
                  id="worker-hub-hf-token"
                  class="font-technical"
                  bind:value={hfTokenInput}
                  disabled={busy}
                  resetKey={open}
                  placeholder={hf?.configured ? m.workers_hub_replace_placeholder() : m.workers_hub_enter_placeholder()}
                  autocomplete="off" />
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={!hfTokenInput.trim() || busy || hubLocked('huggingface')}
                onclick={() => void saveHubToken('huggingface')}>
                {#if savingHub === 'huggingface'}<Spinner data-icon="inline-start" />{/if}
                {m.common_save()}
              </Button>
            </div>
          </div>
        </SettingRow>

        <SettingRow
          title="ModelScope"
          description={m.workers_hub_credentials_write_only_note()}
          labelFor="worker-hub-ms-token"
          layout="stacked">
          <div class="flex w-full flex-col gap-2.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-2">
                <StatusIndicator
                  compact
                  tone={ms?.configured ? 'healthy' : 'neutral'}
                  label={ms?.configured ? m.workers_hub_configured() : m.workers_hub_not_configured()} />
                {#if ms?.configured && ms.updated_at}
                  <span class="font-technical text-xs text-muted-foreground">
                    {formatLogTime(ms.updated_at)}
                  </span>
                {/if}
              </div>
              {#if ms?.configured}
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  class="text-destructive hover:text-destructive"
                  disabled={busy || hubLocked('modelscope')}
                  onclick={() => (deleteConfirmHub = 'modelscope')}>
                  <Trash2Icon data-icon="inline-start" />{m.common_remove()}
                </Button>
              {/if}
            </div>
            <div class="flex flex-wrap items-center gap-2">
              <div class="min-w-0 flex-1">
                <SecretInput
                  id="worker-hub-ms-token"
                  class="font-technical"
                  bind:value={msTokenInput}
                  disabled={busy}
                  resetKey={open}
                  placeholder={ms?.configured ? m.workers_hub_replace_placeholder() : m.workers_hub_enter_placeholder()}
                  autocomplete="off" />
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={!msTokenInput.trim() || busy || hubLocked('modelscope')}
                onclick={() => void saveHubToken('modelscope')}>
                {#if savingHub === 'modelscope'}<Spinner data-icon="inline-start" />{/if}
                {m.common_save()}
              </Button>
            </div>
          </div>
        </SettingRow>
      {/if}
    </SettingsSection>
  </div>
</FormSheet>

<AlertDialog.Root
  open={deleteConfirmHub !== null}
  pending={deletingHub !== null}
  onOpenChange={(nextOpen) => {
    if (!deletingHub && !nextOpen) deleteConfirmHub = null
  }}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.workers_hub_delete_confirm_title({
          hub: deleteConfirmHub === 'huggingface' ? 'Hugging Face' : 'ModelScope',
        })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {m.workers_hub_delete_confirm_description({
          hub: deleteConfirmHub === 'huggingface' ? 'Hugging Face' : 'ModelScope',
        })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel disabled={deletingHub !== null}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={busy || (deleteConfirmHub !== null && hubLocked(deleteConfirmHub))}
        onclick={() => void confirmDeleteHubToken()}>
        {m.common_remove()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
