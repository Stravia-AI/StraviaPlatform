<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'

import {
  admin,
  DEFAULT_IMAGE_COMPRESSION_SETTINGS,
  type ArtifactS3Settings,
  type ArtifactSettings,
  type ImageCompressionSettings,
} from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import FormSection from '#lib/components/form-section.svelte'
import InlineSettingInput from '#lib/components/inline-setting-input.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SecretInput from '#lib/components/secret-input.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import SettingsSheet from '#lib/components/settings/settings-sheet.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

type ArtifactStorageMode = 'internal' | 's3'
type BusyKey = 'storage' | 'external' | 'upload' | 'image_compression'

const KIB = 1024
const MIB = 1024 * 1024
const MAX_MIN_SOURCE_KIB = 100 * 1024

interface ImageCompressionDraft {
  tool_results_static: boolean
  budget_watermark: boolean
  min_source_kib: number | string | null
  max_edge: number | string | null
  jpeg_quality: number | string | null
  trigger_total_mib: number | string | null
  target_total_mib: number | string | null
  keep_recent_turns: number | string | null
}

const queryClient = useQueryClient()
const artifactQuery = createQuery(() => ({ queryKey: ['artifact-settings'], queryFn: admin.settings.artifacts }))
const artifact = $derived(artifactQuery.data)
const needsAddress = $derived(artifact !== undefined && !artifact.client_base_url)
const storageOptions = $derived<readonly SegmentedControlOption<ArtifactStorageMode>[]>([
  { value: 'internal', label: m.artifact_internal_storage() },
  { value: 's3', label: m.artifact_s3_storage() },
])

let busyKey = $state<BusyKey>()
let rowError = $state('')

async function persist(patch: Partial<ArtifactSettings>): Promise<ArtifactSettings> {
  if (!artifact) throw new Error(m.artifact_load_failed())
  const value = { ...artifact, ...patch }
  await admin.settings.saveArtifacts(value)
  queryClient.setQueryData(['artifact-settings'], value)
  return value
}

async function saveImmediately(key: BusyKey, patch: Partial<ArtifactSettings>) {
  busyKey = key
  rowError = ''
  try {
    await persist(patch)
  } catch (cause) {
    rowError = localizeBackendErrorMessage(cause)
  } finally {
    busyKey = undefined
  }
}

async function saveClientAddress(next: string): Promise<string> {
  return (await persist({ client_base_url: next.trim() })).client_base_url
}

// --- S3 Sheet ------------------------------------------------------------
const emptyS3: ArtifactS3Settings = {
  endpoint: '',
  region: '',
  bucket: '',
  access_key_id: '',
  secret_access_key: '',
  session_token: null,
  credentials_expires_at: null,
}

let s3Open = $state(false)
let s3Draft = $state<ArtifactS3Settings>({ ...emptyS3 })
let s3ExpiryText = $state('')
let s3ExpiryInitial = ''
let s3Saving = $state(false)
let s3Error = $state('')

function pad(value: number): string {
  return String(value).padStart(2, '0')
}

function toLocalDatetime(ms: number | null | undefined): string {
  if (ms == null) return ''
  const date = new Date(ms)
  if (Number.isNaN(date.getTime())) return ''
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`
}

function openS3Editor(): void {
  s3Draft = { ...emptyS3, ...artifact?.s3 }
  s3ExpiryText = toLocalDatetime(s3Draft.credentials_expires_at)
  s3ExpiryInitial = s3ExpiryText
  s3Error = ''
  s3Open = true
}

async function saveS3(): Promise<void> {
  s3Saving = true
  s3Error = ''
  try {
    // 未改动的到期时间保留原毫秒值；改动后以本地时间换算。
    const expires =
      s3ExpiryText === s3ExpiryInitial
        ? (s3Draft.credentials_expires_at ?? null)
        : s3ExpiryText === ''
          ? null
          : new Date(s3ExpiryText).getTime()
    await persist({ s3: { ...s3Draft, session_token: s3Draft.session_token || null, credentials_expires_at: expires } })
    s3Open = false
    toast.success(m.artifact_saved())
  } catch (cause) {
    s3Error = localizeBackendErrorMessage(cause)
  } finally {
    s3Saving = false
  }
}

function selectStorage(value: ArtifactStorageMode): void {
  if (!artifact) return
  const current: ArtifactStorageMode = artifact.s3 ? 's3' : 'internal'
  if (value === current) return
  if (value === 's3') openS3Editor()
  else void saveImmediately('storage', { s3: null })
}

// --- External signed downloads Sheet --------------------------------------
let downloadsOpen = $state(false)
let publicUrlDraft = $state('')
let downloadsSaving = $state(false)
let downloadsError = $state('')

function openDownloadsEditor(): void {
  publicUrlDraft = artifact?.file_public_base_url || artifact?.s3?.endpoint || artifact?.client_base_url || ''
  downloadsError = ''
  downloadsOpen = true
}

async function saveDownloads(): Promise<void> {
  downloadsSaving = true
  downloadsError = ''
  try {
    await persist({ external_signed_downloads: true, file_public_base_url: publicUrlDraft.trim() })
    downloadsOpen = false
    toast.success(m.artifact_saved())
  } catch (cause) {
    downloadsError = localizeBackendErrorMessage(cause)
  } finally {
    downloadsSaving = false
  }
}

function toggleExternalDownloads(enabled: boolean): void {
  if (enabled) openDownloadsEditor()
  else void saveImmediately('external', { external_signed_downloads: false })
}

// --- Inline image compression Sheet --------------------------------------
function bytesToKiB(bytes: number): number {
  return Math.round(bytes / KIB)
}

function bytesToMiB(bytes: number): number {
  return Math.round(bytes / MIB)
}

function parseInteger(value: number | string | null | undefined): number | null {
  if (typeof value === 'number') return Number.isInteger(value) ? value : null
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return null
    const parsed = Number(trimmed)
    return Number.isInteger(parsed) ? parsed : null
  }
  return null
}

function toCompressionDraft(source: ImageCompressionSettings): ImageCompressionDraft {
  return {
    tool_results_static: source.tool_results_static,
    budget_watermark: source.budget_watermark,
    min_source_kib: bytesToKiB(source.min_source_bytes),
    max_edge: source.max_edge,
    jpeg_quality: source.jpeg_quality,
    trigger_total_mib: bytesToMiB(source.trigger_total_bytes),
    target_total_mib: bytesToMiB(source.target_total_bytes),
    keep_recent_turns: source.keep_recent_turns,
  }
}

function compressionStrategySummary(settings: ImageCompressionSettings): string {
  if (settings.tool_results_static && settings.budget_watermark) return m.artifact_image_compression_strategy_both()
  if (settings.tool_results_static) return m.artifact_image_compression_strategy_static()
  if (settings.budget_watermark) return m.artifact_image_compression_strategy_budget()
  return m.artifact_image_compression_strategy_none()
}

function compressionSpecSummary(settings: ImageCompressionSettings): string {
  if (settings.budget_watermark) {
    return m.artifact_image_compression_summary_budget({
      maxEdge: settings.max_edge,
      quality: settings.jpeg_quality,
      triggerMiB: bytesToMiB(settings.trigger_total_bytes),
      targetMiB: bytesToMiB(settings.target_total_bytes),
    })
  }
  return m.artifact_image_compression_summary_static({
    maxEdge: settings.max_edge,
    quality: settings.jpeg_quality,
  })
}

let compressionOpen = $state(false)
let compressionDraft = $state<ImageCompressionDraft>(toCompressionDraft(DEFAULT_IMAGE_COMPRESSION_SETTINGS))
let compressionSaving = $state(false)
let compressionError = $state('')

const compressionValidation = $derived.by(() => {
  const maxEdge = parseInteger(compressionDraft.max_edge)
  const jpegQuality = parseInteger(compressionDraft.jpeg_quality)
  const minSourceKiB = parseInteger(compressionDraft.min_source_kib)
  const triggerMiB = parseInteger(compressionDraft.trigger_total_mib)
  const targetMiB = parseInteger(compressionDraft.target_total_mib)
  const keepRecentTurns = parseInteger(compressionDraft.keep_recent_turns)

  const maxEdgeError =
    maxEdge === null || maxEdge < 512 || maxEdge > 4096 ? m.artifact_image_compression_error_max_edge() : ''
  const jpegQualityError =
    jpegQuality === null || jpegQuality < 50 || jpegQuality > 95
      ? m.artifact_image_compression_error_jpeg_quality()
      : ''
  const minSourceError =
    minSourceKiB === null || minSourceKiB < 0 || minSourceKiB > MAX_MIN_SOURCE_KIB
      ? m.artifact_image_compression_error_min_source()
      : ''

  const validTriggerMiB = triggerMiB !== null && triggerMiB >= 1 && triggerMiB <= 128 ? triggerMiB : null
  const triggerError =
    compressionDraft.budget_watermark && validTriggerMiB === null
      ? m.artifact_image_compression_error_trigger_budget()
      : ''
  const targetError =
    compressionDraft.budget_watermark &&
    (targetMiB === null || targetMiB < 1 || targetMiB > 128 || (validTriggerMiB !== null && targetMiB > validTriggerMiB))
      ? m.artifact_image_compression_error_target_budget()
      : ''
  const keepRecentTurnsError =
    compressionDraft.budget_watermark && (keepRecentTurns === null || keepRecentTurns < 0 || keepRecentTurns > 10)
      ? m.artifact_image_compression_error_keep_recent_turns()
      : ''

  return {
    maxEdge,
    jpegQuality,
    minSourceKiB,
    triggerMiB,
    targetMiB,
    keepRecentTurns,
    maxEdgeError,
    jpegQualityError,
    minSourceError,
    triggerError,
    targetError,
    keepRecentTurnsError,
    valid:
      !maxEdgeError && !jpegQualityError && !minSourceError && !triggerError && !targetError && !keepRecentTurnsError,
  }
})

function compressionDraftSnapshot(): readonly (boolean | string)[] {
  return [
    compressionDraft.tool_results_static,
    compressionDraft.budget_watermark,
    String(compressionDraft.min_source_kib ?? ''),
    String(compressionDraft.max_edge ?? ''),
    String(compressionDraft.jpeg_quality ?? ''),
    String(compressionDraft.trigger_total_mib ?? ''),
    String(compressionDraft.target_total_mib ?? ''),
    String(compressionDraft.keep_recent_turns ?? ''),
  ]
}

function openImageCompressionEditor(): void {
  compressionDraft = toCompressionDraft(artifact?.image_compression ?? DEFAULT_IMAGE_COMPRESSION_SETTINGS)
  compressionError = ''
  compressionOpen = true
}

async function saveImageCompression(): Promise<void> {
  if (!artifact || !compressionValidation.valid) return
  const { maxEdge, jpegQuality, minSourceKiB, triggerMiB, targetMiB, keepRecentTurns } = compressionValidation
  if (maxEdge === null || jpegQuality === null || minSourceKiB === null) return
  const budgetActive = compressionDraft.budget_watermark
  if (budgetActive && (triggerMiB === null || targetMiB === null || keepRecentTurns === null)) return

  compressionSaving = true
  compressionError = ''
  try {
    const current = artifact.image_compression
    const triggerBytes = budgetActive && triggerMiB !== null ? triggerMiB * MIB : current.trigger_total_bytes
    const targetBytes = budgetActive && targetMiB !== null ? targetMiB * MIB : current.target_total_bytes
    const recentTurns = budgetActive && keepRecentTurns !== null ? keepRecentTurns : current.keep_recent_turns
    await persist({
      image_compression: {
        enabled: current.enabled,
        tool_results_static: compressionDraft.tool_results_static,
        budget_watermark: budgetActive,
        min_source_bytes: minSourceKiB * KIB,
        max_edge: maxEdge,
        jpeg_quality: jpegQuality,
        trigger_total_bytes: triggerBytes,
        target_total_bytes: targetBytes,
        keep_recent_turns: recentTurns,
      },
    })
    compressionOpen = false
    toast.success(m.artifact_saved())
  } catch (cause) {
    compressionError = localizeBackendErrorMessage(cause)
  } finally {
    compressionSaving = false
  }
}
</script>

<SettingsSection id="artifacts" title={m.artifact_settings_title()} badge={m.common_beta()}>
  {#if artifactQuery.error}
    <div class="p-4">
      <RequestFailure
        title={m.artifact_load_failed()}
        message={localizeBackendErrorMessage(artifactQuery.error)}
        retry={() => void artifactQuery.refetch()}
        retrying={artifactQuery.isFetching} />
    </div>
  {:else if artifact}
    <SettingRow
      title={m.artifact_client_base_url()}
      labelFor="artifact-client-base-url"
      hint={m.artifact_client_base_help()}
      layout="stacked">
      {#snippet children({ titleId })}
        <InlineSettingInput
          id="artifact-client-base-url"
          type="url"
          technical
          labelledby={titleId}
          value={artifact.client_base_url}
          onSave={saveClientAddress} />
      {/snippet}
    </SettingRow>

    <SettingRow title={m.artifact_storage()}>
      {#snippet children({ titleId })}
        {#if busyKey === 'storage'}<Spinner class="shrink-0" aria-label={m.settings_saving()} />{/if}
        <SegmentedControl
          id="artifact-storage"
          options={storageOptions}
          value={artifact.s3 ? 's3' : 'internal'}
          onValueChange={selectStorage}
          ariaLabelledby={titleId}
          disabled={busyKey === 'storage'}
          busy={busyKey === 'storage'} />
      {/snippet}
    </SettingRow>
    {#if artifact.s3}
      <SettingRow nested title={m.artifact_s3_settings()} value={artifact.s3.bucket} onedit={openS3Editor} />
    {/if}

    <SettingRow
      layout="inline"
      title={m.artifact_external_downloads()}
      labelFor="artifact-external-downloads"
      description={needsAddress ? m.artifact_save_address_first() : undefined}>
      {#if busyKey === 'external'}<Spinner aria-label={m.settings_saving()} />{/if}
      <Switch
        id="artifact-external-downloads"
        bind:checked={() => artifact.external_signed_downloads, toggleExternalDownloads}
        disabled={busyKey === 'external' || needsAddress} />
    </SettingRow>
    {#if artifact.external_signed_downloads}
      <SettingRow
        nested
        title={m.artifact_public_base_url()}
        value={artifact.file_public_base_url ?? ''}
        onedit={openDownloadsEditor} />
    {/if}

    <SettingRow
      layout="inline"
      title={m.artifact_upload_injection()}
      labelFor="artifact-upload-injection"
      description={needsAddress ? m.artifact_save_address_first() : m.artifact_upload_help()}>
      {#if busyKey === 'upload'}<Spinner aria-label={m.settings_saving()} />{/if}
      <Switch
        id="artifact-upload-injection"
        bind:checked={
          () => artifact.upload_prompt_injection,
          (enabled: boolean) => void saveImmediately('upload', { upload_prompt_injection: enabled })
        }
        disabled={busyKey === 'upload' || needsAddress} />
    </SettingRow>

    <SettingRow
      layout="inline"
      title={m.artifact_image_compression()}
      labelFor="artifact-image-compression"
      description={needsAddress
        ? m.artifact_save_address_first_compression()
        : m.artifact_image_compression_help()}>
      {#if busyKey === 'image_compression'}<Spinner aria-label={m.settings_saving()} />{/if}
      <Switch
        id="artifact-image-compression"
        bind:checked={
          () => artifact.image_compression.enabled,
          (enabled: boolean) =>
            void saveImmediately('image_compression', {
              image_compression: { ...artifact.image_compression, enabled },
            })
        }
        disabled={busyKey === 'image_compression' || needsAddress} />
    </SettingRow>
    {#if artifact.image_compression.enabled}
      <SettingRow
        nested
        title={m.artifact_image_compression_policy()}
        description={compressionStrategySummary(artifact.image_compression)}
        value={compressionSpecSummary(artifact.image_compression)}
        onedit={needsAddress ? undefined : openImageCompressionEditor} />
    {/if}
    {#if rowError}<Field.FieldError role="alert" class="px-4 pb-3">{rowError}</Field.FieldError>{/if}
  {:else}
    <div class="flex flex-col gap-3 p-4" aria-busy="true"><Skeleton class="h-9" /><Skeleton class="h-9" /></div>
  {/if}
</SettingsSection>

<SettingsSheet
  bind:open={s3Open}
  title={m.artifact_s3_settings()}
  draft={() => [s3Draft, s3ExpiryText]}
  submitLabel={m.artifact_save()}
  saving={s3Saving}
  error={s3Error}
  onsubmit={saveS3}>
  <Field.FieldGroup>
    <Field.Field>
      <Field.FieldLabel for="artifact-s3-endpoint">{m.artifact_s3_endpoint()}</Field.FieldLabel>
      <Input id="artifact-s3-endpoint" bind:value={s3Draft.endpoint} disabled={s3Saving} />
    </Field.Field>
    <Field.Field>
      <Field.FieldLabel for="artifact-s3-region">{m.artifact_s3_region()}</Field.FieldLabel>
      <Input id="artifact-s3-region" bind:value={s3Draft.region} disabled={s3Saving} />
    </Field.Field>
    <Field.Field>
      <Field.FieldLabel for="artifact-s3-bucket">{m.artifact_s3_bucket()}</Field.FieldLabel>
      <Input id="artifact-s3-bucket" bind:value={s3Draft.bucket} disabled={s3Saving} />
    </Field.Field>
    <Field.Field>
      <Field.FieldLabel for="artifact-s3-access_key_id">{m.artifact_s3_access_key()}</Field.FieldLabel>
      <Input id="artifact-s3-access_key_id" bind:value={s3Draft.access_key_id} disabled={s3Saving} />
    </Field.Field>
    <Field.Field>
      <Field.FieldLabel for="artifact-s3-secret_access_key">{m.artifact_s3_secret_key()}</Field.FieldLabel>
      <SecretInput
        id="artifact-s3-secret_access_key"
        bind:value={s3Draft.secret_access_key}
        disabled={s3Saving}
        resetKey={s3Open} />
    </Field.Field>
    <Field.Field>
      <Field.FieldLabel for="artifact-s3-session_token">{m.artifact_s3_session_token()}</Field.FieldLabel>
      <SecretInput
        id="artifact-s3-session_token"
        value={s3Draft.session_token ?? ''}
        oninput={(event: Event) => (s3Draft.session_token = (event.currentTarget as HTMLInputElement).value || null)}
        disabled={s3Saving}
        resetKey={s3Open} />
    </Field.Field>
    <Field.Field size="datetime">
      <Field.FieldLabel for="artifact-s3-expiry">{m.artifact_s3_expiry()}</Field.FieldLabel>
      <Field.FieldDescription>{m.artifact_s3_expiry_help()}</Field.FieldDescription>
      <Input id="artifact-s3-expiry" type="datetime-local" bind:value={s3ExpiryText} disabled={s3Saving} />
    </Field.Field>
  </Field.FieldGroup>
</SettingsSheet>

<SettingsSheet
  bind:open={downloadsOpen}
  title={m.artifact_external_downloads()}
  draft={() => publicUrlDraft}
  submitLabel={artifact?.external_signed_downloads ? m.artifact_save() : m.artifact_external_downloads_enable()}
  saving={downloadsSaving}
  submitDisabled={!publicUrlDraft.trim()}
  error={downloadsError}
  onsubmit={saveDownloads}>
  <Field.FieldGroup>
    <Field.Field>
      <Field.FieldLabel for="artifact-public-base-url">{m.artifact_public_base_url()}</Field.FieldLabel>
      <Input
        id="artifact-public-base-url"
        class="font-technical"
        bind:value={publicUrlDraft}
        disabled={downloadsSaving} />
      <Field.FieldDescription>
        {artifact?.s3 ? m.artifact_s3_warning() : m.artifact_public_warning()}
      </Field.FieldDescription>
    </Field.Field>
    <p class="text-sm text-muted-foreground">{m.artifact_transfer_warning()}</p>
  </Field.FieldGroup>
</SettingsSheet>

<SettingsSheet
  bind:open={compressionOpen}
  title={m.artifact_image_compression()}
  draft={compressionDraftSnapshot}
  submitLabel={m.artifact_save()}
  saving={compressionSaving}
  submitDisabled={!compressionValidation.valid}
  error={compressionError}
  onsubmit={saveImageCompression}
  onclose={() => (compressionError = '')}>
  <div class="flex flex-col gap-6">
    <FormSection title={m.artifact_image_compression_rules()}>
      <div class="flex flex-col">
        <SettingRow
          layout="inline"
          title={m.artifact_image_compression_tool_results()}
          labelFor="artifact-image-compression-tool-results"
          hint={m.artifact_image_compression_tool_results_help()}>
          <Switch
            id="artifact-image-compression-tool-results"
            bind:checked={compressionDraft.tool_results_static}
            disabled={compressionSaving} />
        </SettingRow>
        <SettingRow
          layout="inline"
          title={m.artifact_image_compression_budget_watermark()}
          labelFor="artifact-image-compression-budget-watermark"
          hint={m.artifact_image_compression_budget_watermark_help()}>
          <Switch
            id="artifact-image-compression-budget-watermark"
            bind:checked={compressionDraft.budget_watermark}
            disabled={compressionSaving} />
        </SettingRow>
      </div>
      {#if !compressionDraft.tool_results_static && !compressionDraft.budget_watermark}
        <p class="text-xs text-muted-foreground">{m.artifact_image_compression_no_rules_warning()}</p>
      {/if}
    </FormSection>

    <FormSection title={m.artifact_image_compression_output()}>
      <Field.FieldGroup>
        <Field.Field size="number" data-invalid={compressionValidation.maxEdgeError ? true : undefined}>
          <Field.FieldLabel
            for="artifact-image-compression-max-edge"
            hint={m.artifact_image_compression_max_edge_help()}>
            {m.artifact_image_compression_max_edge()}
          </Field.FieldLabel>
          <InputGroup.Root>
            <InputGroup.Input
              id="artifact-image-compression-max-edge"
              type="number"
              min={512}
              max={4096}
              step={1}
              inputmode="numeric"
              class="font-technical"
              bind:value={compressionDraft.max_edge}
              disabled={compressionSaving}
              aria-invalid={compressionValidation.maxEdgeError ? true : undefined}
              aria-describedby={compressionValidation.maxEdgeError
                ? 'artifact-image-compression-max-edge-error'
                : undefined} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">{m.artifact_image_compression_unit_px()}</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
          {#if compressionValidation.maxEdgeError}
            <Field.FieldError id="artifact-image-compression-max-edge-error">
              {compressionValidation.maxEdgeError}
            </Field.FieldError>
          {/if}
        </Field.Field>

        <Field.Field size="number" data-invalid={compressionValidation.jpegQualityError ? true : undefined}>
          <Field.FieldLabel
            for="artifact-image-compression-jpeg-quality"
            hint={m.artifact_image_compression_jpeg_quality_help()}>
            {m.artifact_image_compression_jpeg_quality()}
          </Field.FieldLabel>
          <Input
            id="artifact-image-compression-jpeg-quality"
            type="number"
            min={50}
            max={95}
            step={1}
            inputmode="numeric"
            class="font-technical"
            bind:value={compressionDraft.jpeg_quality}
            disabled={compressionSaving}
            aria-invalid={compressionValidation.jpegQualityError ? true : undefined}
            aria-describedby={compressionValidation.jpegQualityError
              ? 'artifact-image-compression-jpeg-quality-error'
              : undefined} />
          {#if compressionValidation.jpegQualityError}
            <Field.FieldError id="artifact-image-compression-jpeg-quality-error">
              {compressionValidation.jpegQualityError}
            </Field.FieldError>
          {/if}
        </Field.Field>

        <Field.Field size="number" data-invalid={compressionValidation.minSourceError ? true : undefined}>
          <Field.FieldLabel
            for="artifact-image-compression-min-source"
            hint={m.artifact_image_compression_min_source_help()}>
            {m.artifact_image_compression_min_source()}
          </Field.FieldLabel>
          <InputGroup.Root>
            <InputGroup.Input
              id="artifact-image-compression-min-source"
              type="number"
              min={0}
              max={MAX_MIN_SOURCE_KIB}
              step={1}
              inputmode="numeric"
              class="font-technical"
              bind:value={compressionDraft.min_source_kib}
              disabled={compressionSaving}
              aria-invalid={compressionValidation.minSourceError ? true : undefined}
              aria-describedby={compressionValidation.minSourceError
                ? 'artifact-image-compression-min-source-error'
                : undefined} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">
                {m.artifact_image_compression_unit_kib()}
              </InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
          {#if compressionValidation.minSourceError}
            <Field.FieldError id="artifact-image-compression-min-source-error">
              {compressionValidation.minSourceError}
            </Field.FieldError>
          {/if}
        </Field.Field>
      </Field.FieldGroup>
    </FormSection>

    {#if compressionDraft.budget_watermark}
      <FormSection title={m.artifact_image_compression_budget_section()}>
        <Field.FieldGroup>
          <Field.Field size="number" data-invalid={compressionValidation.triggerError ? true : undefined}>
            <Field.FieldLabel
              for="artifact-image-compression-trigger-budget"
              hint={m.artifact_image_compression_trigger_budget_help()}>
              {m.artifact_image_compression_trigger_budget()}
            </Field.FieldLabel>
            <InputGroup.Root>
              <InputGroup.Input
                id="artifact-image-compression-trigger-budget"
                type="number"
                min={1}
                max={128}
                step={1}
                inputmode="numeric"
                class="font-technical"
                bind:value={compressionDraft.trigger_total_mib}
                disabled={compressionSaving}
                aria-invalid={compressionValidation.triggerError ? true : undefined}
                aria-describedby={compressionValidation.triggerError
                  ? 'artifact-image-compression-trigger-budget-error'
                  : undefined} />
              <InputGroup.Addon align="inline-end">
                <InputGroup.Text class="font-technical text-xs">
                  {m.artifact_image_compression_unit_mib()}
                </InputGroup.Text>
              </InputGroup.Addon>
            </InputGroup.Root>
            {#if compressionValidation.triggerError}
              <Field.FieldError id="artifact-image-compression-trigger-budget-error">
                {compressionValidation.triggerError}
              </Field.FieldError>
            {/if}
          </Field.Field>

          <Field.Field size="number" data-invalid={compressionValidation.targetError ? true : undefined}>
            <Field.FieldLabel
              for="artifact-image-compression-target-budget"
              hint={m.artifact_image_compression_target_budget_help()}>
              {m.artifact_image_compression_target_budget()}
            </Field.FieldLabel>
            <InputGroup.Root>
              <InputGroup.Input
                id="artifact-image-compression-target-budget"
                type="number"
                min={1}
                max={128}
                step={1}
                inputmode="numeric"
                class="font-technical"
                bind:value={compressionDraft.target_total_mib}
                disabled={compressionSaving}
                aria-invalid={compressionValidation.targetError ? true : undefined}
                aria-describedby={compressionValidation.targetError
                  ? 'artifact-image-compression-target-budget-error'
                  : undefined} />
              <InputGroup.Addon align="inline-end">
                <InputGroup.Text class="font-technical text-xs">
                  {m.artifact_image_compression_unit_mib()}
                </InputGroup.Text>
              </InputGroup.Addon>
            </InputGroup.Root>
            {#if compressionValidation.targetError}
              <Field.FieldError id="artifact-image-compression-target-budget-error">
                {compressionValidation.targetError}
              </Field.FieldError>
            {/if}
          </Field.Field>

          <Field.Field size="number" data-invalid={compressionValidation.keepRecentTurnsError ? true : undefined}>
            <Field.FieldLabel
              for="artifact-image-compression-keep-recent-turns"
              hint={m.artifact_image_compression_keep_recent_turns_help()}>
              {m.artifact_image_compression_keep_recent_turns()}
            </Field.FieldLabel>
            <Input
              id="artifact-image-compression-keep-recent-turns"
              type="number"
              min={0}
              max={10}
              step={1}
              inputmode="numeric"
              class="font-technical"
              bind:value={compressionDraft.keep_recent_turns}
              disabled={compressionSaving}
              aria-invalid={compressionValidation.keepRecentTurnsError ? true : undefined}
              aria-describedby={compressionValidation.keepRecentTurnsError
                ? 'artifact-image-compression-keep-recent-turns-error'
                : undefined} />
            {#if compressionValidation.keepRecentTurnsError}
              <Field.FieldError id="artifact-image-compression-keep-recent-turns-error">
                {compressionValidation.keepRecentTurnsError}
              </Field.FieldError>
            {/if}
          </Field.Field>
        </Field.FieldGroup>
      </FormSection>
    {/if}
  </div>
</SettingsSheet>
