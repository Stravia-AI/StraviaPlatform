<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { createSettingWrite } from './setting-write.js'
import { toast } from 'svelte-sonner'

import {
  admin,
  type ArtifactS3Settings,
  type ArtifactSettings,
  type ImageCompressionSettings,
} from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import DateTimePicker from '#lib/components/date-time-picker.svelte'
import { localDateTime } from '#lib/local-date-time.js'
import ArtifactCompressionPolicy from './artifact-compression-policy.svelte'
import InlineSettingInput from '#lib/components/inline-setting-input.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SecretInput from '#lib/components/secret-input.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import FormSheet from '#lib/components/form-sheet.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

type ArtifactStorageMode = 'internal' | 's3'
type Row = 'storage' | 'external' | 'upload' | 'image_compression'
type ArtifactPatch = Omit<Partial<ArtifactSettings>, 'image_compression'> & {
  image_compression?: Partial<ImageCompressionSettings>
}

const queryKey = ['artifact-settings'] as const
const artifactQuery = createQuery(() => ({ queryKey, queryFn: admin.settings.artifacts }))
const artifact = $derived(artifactQuery.data)
const needsAddress = $derived(artifact !== undefined && !artifact.client_base_url)
const storageOptions = $derived<readonly SegmentedControlOption<ArtifactStorageMode>[]>([
  { value: 'internal', label: m.artifact_internal_storage() },
  { value: 's3', label: m.artifact_s3_storage() },
])

const busy = $state<Partial<Record<Row, boolean>>>({})
const errors = $state<Partial<Record<Row, string>>>({})
const persist = createSettingWrite<ArtifactPatch, ArtifactSettings>(queryKey, async (patch, current) => {
  if (!current) throw new Error(m.artifact_load_failed())
  const value = {
    ...current,
    ...patch,
    image_compression: patch.image_compression
      ? { ...current.image_compression, ...patch.image_compression }
      : current.image_compression,
  }
  await admin.settings.saveArtifacts(value)
  return value
})

async function saveImmediately(key: Row, patch: ArtifactPatch) {
  if (busy[key]) return
  busy[key] = true
  errors[key] = ''
  try {
    await persist(patch)
  } catch (cause) {
    errors[key] = localizeBackendErrorMessage(cause)
  } finally {
    busy[key] = false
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

function openS3Editor(): void {
  s3Draft = { ...emptyS3, ...artifact?.s3 }
  s3ExpiryText = localDateTime(s3Draft.credentials_expires_at)
  s3ExpiryInitial = s3ExpiryText
  s3Error = ''
  s3Open = true
}

async function saveS3(): Promise<void> {
  if (s3Saving) return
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
    errors.storage = ''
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
  if (downloadsSaving) return
  downloadsSaving = true
  downloadsError = ''
  try {
    await persist({ external_signed_downloads: true, file_public_base_url: publicUrlDraft.trim() })
    errors.external = ''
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
</script>

{#snippet rowError(key: Row)}
  {#if errors[key]}
    <Field.FieldError id={`artifact-${key}-error`} class="px-4 pb-3">{errors[key]}</Field.FieldError>
  {/if}
{/snippet}

{#snippet toggle(
  key: Row,
  id: string,
  title: string,
  description: string | undefined,
  checked: boolean,
  onchange: (enabled: boolean) => void,
)}
  <SettingRow layout="inline" {title} labelFor={id} {description}>
    {#snippet children({ descriptionId })}
      {#if busy[key]}<Spinner aria-label={m.settings_saving()} />{/if}
      <Switch
        {id}
        aria-describedby={[descriptionId, errors[key] && `artifact-${key}-error`].filter(Boolean).join(' ') ||
          undefined}
        aria-busy={busy[key]}
        bind:checked={() => checked, onchange}
        disabled={busy[key] || needsAddress} />
    {/snippet}
  </SettingRow>
  {@render rowError(key)}
{/snippet}

<SettingsSection id="artifacts" title={m.artifact_settings_title()} badge={m.common_beta()}>
  {#if artifactQuery.error}
    <div class="p-4">
      <RequestFailure
        title={m.artifact_load_failed()}
        message={localizeBackendErrorMessage(artifactQuery.error)}
        retry={() => void artifactQuery.refetch()}
        retrying={artifactQuery.isFetching} />
    </div>
  {/if}
  {#if artifact}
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
        {#if busy.storage}<Spinner class="shrink-0" aria-label={m.settings_saving()} />{/if}
        <SegmentedControl
          id="artifact-storage"
          options={storageOptions}
          value={artifact.s3 ? 's3' : 'internal'}
          onValueChange={selectStorage}
          ariaLabelledby={titleId}
          ariaDescribedby={errors.storage ? 'artifact-storage-error' : undefined}
          disabled={busy.storage}
          busy={busy.storage} />
      {/snippet}
    </SettingRow>
    {@render rowError('storage')}
    {#if artifact.s3}
      <SettingRow
        nested
        title={m.artifact_s3_settings()}
        value={artifact.s3.bucket}
        onedit={busy.storage ? undefined : openS3Editor} />
    {/if}

    {@render toggle(
      'external',
      'artifact-external-downloads',
      m.artifact_external_downloads(),
      needsAddress ? m.artifact_save_address_first() : undefined,
      artifact.external_signed_downloads,
      toggleExternalDownloads,
    )}
    {#if artifact.external_signed_downloads}
      <SettingRow
        nested
        title={m.artifact_public_base_url()}
        value={artifact.file_public_base_url ?? ''}
        onedit={busy.external ? undefined : openDownloadsEditor} />
    {/if}

    {@render toggle(
      'upload',
      'artifact-upload-injection',
      m.artifact_upload_injection(),
      needsAddress ? m.artifact_save_address_first() : m.artifact_upload_help(),
      artifact.upload_prompt_injection,
      (enabled) => void saveImmediately('upload', { upload_prompt_injection: enabled }),
    )}
    {@render toggle(
      'image_compression',
      'artifact-image-compression',
      m.artifact_image_compression(),
      needsAddress ? m.artifact_save_address_first_compression() : m.artifact_image_compression_help(),
      artifact.image_compression.enabled,
      (enabled) => void saveImmediately('image_compression', { image_compression: { enabled } }),
    )}
    <ArtifactCompressionPolicy
      settings={artifact.image_compression}
      disabled={needsAddress || !!busy.image_compression}
      onsave={async (image_compression: Partial<Omit<ImageCompressionSettings, 'enabled'>>) => {
        await persist({ image_compression })
        errors.image_compression = ''
      }} />
  {:else if artifactQuery.isPending}
    <div class="flex flex-col gap-3 p-4" aria-busy="true"><Skeleton class="h-9" /><Skeleton class="h-9" /></div>
  {/if}
</SettingsSection>

<FormSheet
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
      <DateTimePicker id="artifact-s3-expiry" bind:value={s3ExpiryText} disabled={s3Saving} />
    </Field.Field>
  </Field.FieldGroup>
</FormSheet>

<FormSheet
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
</FormSheet>
