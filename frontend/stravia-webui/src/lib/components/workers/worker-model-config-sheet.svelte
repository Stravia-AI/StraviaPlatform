<script lang="ts">
import { needsVerification } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import PlusIcon from '@lucide/svelte/icons/plus'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import { admin, runWorkerWrite, workerWriteGuard } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftBaseline } from '#lib/draft-guard.svelte.js'
import { TEXT_ENGINE } from '#lib/worker-text.js'
import type { WorkerDetailView, WorkerModelInventoryItem, WorkerModelSelectionPolicy } from '#lib/types/worker.js'
import {
  parseTtsDefaults,
  serializeTtsDefaults,
  validateVoiceAliasRows,
  type VoiceAliasRow,
} from '#lib/worker-models-workspace.js'
import FormSheet from '#lib/components/form-sheet.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  open?: boolean
  worker: WorkerDetailView
  model: WorkerModelInventoryItem | null
  onSaved?: (updated: WorkerModelInventoryItem) => void
}

let { open = $bindable(false), worker, model = $bindable(), onSaved }: Props = $props()

const queryClient = useQueryClient()
const modelLocked = workerWriteGuard(queryClient, 'worker-models')
const verifying = $derived(modelLocked(worker.id))

interface ConfigFormState {
  displayName: string
  selectionPolicy: WorkerModelSelectionPolicy
  defaultVoice: string
  voiceAliases: VoiceAliasRow[]
  fallbackUnknownVoiceToDefault: boolean
}

function formFromModel(item: WorkerModelInventoryItem | null): ConfigFormState {
  const tts = parseTtsDefaults(item?.defaults_json)
  return {
    displayName: item?.display_name ?? '',
    selectionPolicy: item?.selection_policy === 'force_disabled' ? 'force_disabled' : 'auto',
    defaultVoice: tts.defaultVoice,
    voiceAliases: tts.voiceAliases.map((row) => ({ ...row })),
    fallbackUnknownVoiceToDefault: tts.fallbackUnknownVoiceToDefault,
  }
}

let form = $state<ConfigFormState>(formFromModel(untrack(() => model)))
let saving = $state(false)
let saveError = $state('')
let needsBaseline = $state(false)
$effect(() => {
  if (!open || !model) {
    needsBaseline = false
    return
  }
  if (!needsBaseline || verifying || saving) return
  // 核实锁仅由非手动的成功 GET 释放；失败时保留用户草稿。
  const current = queryClient
    .getQueryData<WorkerModelInventoryItem[]>(['worker-models', worker.id])
    ?.find((item) => item.engine_id === model?.engine_id && item.model_id === model?.model_id)
  if (!current) {
    open = false
    return
  }
  model = current
  form = formFromModel(current)
  syncedUpdatedAt = current.updated_at
  baseline.reset()
  needsBaseline = false
  saveError = ''
})
let syncedModelIdentity = ''
let syncedUpdatedAt: number | null = null

const baseline = new DraftBaseline(() => form)

$effect(() => {
  if (!open || !model) {
    syncedModelIdentity = ''
    syncedUpdatedAt = null
    saveError = ''
    return
  }
  const identity = `${model.engine_id}:${model.model_id}`
  if (identity !== syncedModelIdentity) {
    syncedModelIdentity = identity
    syncedUpdatedAt = model.updated_at
    form = formFromModel(model)
    baseline.reset()
    saveError = ''
    return
  }
  if (!needsBaseline && model.updated_at !== syncedUpdatedAt && !baseline.dirty && !saving) {
    syncedUpdatedAt = model.updated_at
    form = formFromModel(model)
    baseline.reset()
  }
})

const selectionPolicyOptions: SegmentedControlOption<WorkerModelSelectionPolicy>[] = $derived([
  { value: 'auto', label: m.workers_models_policy_auto() },
  { value: 'force_disabled', label: m.workers_models_policy_force_disabled() },
])

const isTtsCapable = $derived.by(() => {
  if (!model || model.engine_id === TEXT_ENGINE) return false
  const purposes = model.capabilities.supported_purposes ?? []
  return (
    purposes.includes('audio_speech') ||
    model.capabilities.builtin_voices.length > 0 ||
    Boolean(model.capabilities.default_voice) ||
    Boolean(model.defaults_json && ('default_voice' in model.defaults_json || 'voice_aliases' in model.defaults_json))
  )
})

const aliasValidation = $derived(validateVoiceAliasRows(form.voiceAliases))

const validationError = $derived.by(() => {
  if (aliasValidation.duplicateAliases.length > 0) {
    return m.workers_models_voice_alias_duplicate({ alias: aliasValidation.duplicateAliases[0] })
  }
  if (aliasValidation.incompleteCount > 0) {
    return m.workers_models_voice_alias_incomplete()
  }
  return ''
})

function addAliasRow(): void {
  form.voiceAliases = [...form.voiceAliases, { alias: '', target: form.defaultVoice.trim() || '' }]
}

function removeAliasRow(index: number): void {
  form.voiceAliases = form.voiceAliases.filter((_, i) => i !== index)
}

function updateAliasField(index: number, field: 'alias' | 'target', value: string): void {
  form.voiceAliases = form.voiceAliases.map((row, i) => (i === index ? { ...row, [field]: value } : row))
}

async function handleSave(): Promise<void> {
  if (!model || verifying || needsBaseline || saving || validationError) return

  saving = true
  saveError = ''
  try {
    const defaultsJson = isTtsCapable
      ? serializeTtsDefaults(
          {
            defaultVoice: form.defaultVoice,
            voiceAliases: form.voiceAliases,
            fallbackUnknownVoiceToDefault: form.fallbackUnknownVoiceToDefault,
          },
          model.defaults_json,
        )
      : undefined
    const trimmedName = form.displayName.trim()
    const target = model
    await runWorkerWrite(queryClient, 'worker-models', worker.id, async () => {
      const updated = await admin.workers.models.update(worker.id, target.engine_id, target.model_id, {
        display_name: trimmedName ? trimmedName : null,
        selection_policy: form.selectionPolicy,
        defaults_json: defaultsJson,
      })
      baseline.reset()
      toast.success(m.workers_models_config_saved({ name: updated.display_name?.trim() || updated.model_id }))
      open = false
      onSaved?.(updated)
    })
  } catch (error) {
    saveError = localizeBackendErrorMessage(error)
    if (needsVerification(error)) needsBaseline = true
  } finally {
    saving = false
  }
}
</script>

{#if model}
  <FormSheet
    bind:open
    width="40rem"
    title={m.workers_models_config_title()}
    draft={baseline}
    submitLabel={m.workers_save_settings()}
    submitDisabled={verifying || needsBaseline || Boolean(validationError) || !baseline.dirty}
    error={validationError || saveError}
    {saving}
    onsubmit={handleSave}>
    <div class="flex flex-wrap items-center gap-2">
      {#if needsBaseline}<Button
          type="button"
          variant="outline"
          disabled={saving}
          onclick={() => queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] })}>
          {m.workers_switch_refresh()}
        </Button>{/if}
      <Badge variant="outline" size="compact" class="font-technical">{model.engine_id}</Badge>
      <TechnicalValue value={model.model_id} copyable class="text-muted-foreground" />
    </div>
    <div class="flex flex-col gap-8">
      <SettingsSection id="worker-model-general" title={m.workers_models_config_general_section()}>
        <fieldset class="m-0 border-0 p-0" disabled={saving || verifying || needsBaseline}>
          <SettingRow
            title={m.workers_models_config_display_name()}
            labelFor="worker-model-display-name"
            hint={m.workers_models_config_display_name_hint()}
            layout="stacked">
            <Input id="worker-model-display-name" bind:value={form.displayName} placeholder={model.model_id} />
          </SettingRow>

          <SettingRow
            title={m.workers_models_config_selection_policy()}
            hint={m.workers_models_config_selection_policy_hint()}
            layout="auto">
            {#snippet children({ titleId })}
              <SegmentedControl
                options={selectionPolicyOptions}
                value={form.selectionPolicy}
                ariaLabelledby={titleId}
                onValueChange={(value: WorkerModelSelectionPolicy) => {
                  form.selectionPolicy = value
                }} />
            {/snippet}
          </SettingRow>
        </fieldset>
      </SettingsSection>

      <SettingsSection
        id="worker-model-tts-defaults"
        title={isTtsCapable ? m.workers_models_config_tts_section() : m.workers_models_config_voice_defaults_section()}>
        <fieldset class="m-0 border-0 p-0" disabled={saving || verifying || needsBaseline}>
          <SettingRow
            title={m.workers_models_config_default_voice()}
            labelFor="worker-model-default-voice"
            hint={m.workers_models_config_default_voice_hint()}
            layout="stacked">
            <div class="flex w-full flex-col gap-2">
              <Input
                id="worker-model-default-voice"
                class="font-technical"
                bind:value={form.defaultVoice}
                placeholder={model.capabilities.default_voice || 'af_heart'} />
              {#if model.capabilities.builtin_voices.length > 0}
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="text-xs text-muted-foreground">{m.workers_models_config_builtin_voices()}</span>
                  {#each model.capabilities.builtin_voices.slice(0, 12) as voice (voice)}
                    <Button
                      type="button"
                      variant={form.defaultVoice.trim() === voice ? 'default' : 'outline'}
                      size="xs"
                      class="font-technical text-[11px]"
                      onclick={() => (form.defaultVoice = voice)}>
                      {voice}
                    </Button>
                  {/each}
                </div>
              {/if}
            </div>
          </SettingRow>

          <SettingRow
            title={m.workers_models_config_voice_aliases()}
            hint={m.workers_models_config_voice_aliases_hint()}
            layout="stacked">
            <div class="flex w-full flex-col gap-2.5" data-slot="voice-aliases-editor">
              {#if form.voiceAliases.length === 0}
                <p class="text-xs text-muted-foreground">{m.workers_models_config_voice_aliases_empty()}</p>
              {:else}
                <div class="flex flex-col gap-2">
                  {#each form.voiceAliases as row, idx (idx)}
                    <div class="grid grid-cols-[1fr_1fr_auto] items-center gap-2">
                      <Field.Field>
                        <Input
                          aria-label={m.workers_models_config_alias_key_aria({ index: idx + 1 })}
                          class="font-technical text-xs"
                          placeholder="alloy"
                          value={row.alias}
                          oninput={(e: Event) =>
                            updateAliasField(idx, 'alias', (e.currentTarget as HTMLInputElement).value)} />
                      </Field.Field>
                      <Field.Field>
                        <Input
                          aria-label={m.workers_models_config_alias_target_aria({ index: idx + 1 })}
                          class="font-technical text-xs"
                          placeholder={model.capabilities.default_voice || 'af_heart'}
                          value={row.target}
                          oninput={(e: Event) =>
                            updateAliasField(idx, 'target', (e.currentTarget as HTMLInputElement).value)} />
                      </Field.Field>
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon-sm"
                        class="text-muted-foreground hover:text-destructive"
                        aria-label={m.workers_models_config_remove_alias_aria({ index: idx + 1 })}
                        onclick={() => removeAliasRow(idx)}>
                        <Trash2Icon class="size-4" />
                      </Button>
                    </div>
                  {/each}
                </div>
              {/if}

              <div>
                <Button type="button" variant="outline" size="sm" onclick={addAliasRow}>
                  <PlusIcon data-icon="inline-start" />{m.workers_models_config_add_alias()}
                </Button>
              </div>
            </div>
          </SettingRow>

          <SettingRow
            title={m.workers_models_config_fallback_voice()}
            hint={m.workers_models_config_fallback_voice_hint()}
            layout="inline">
            {#snippet children({ titleId })}
              <Switch aria-labelledby={titleId} bind:checked={form.fallbackUnknownVoiceToDefault} />
            {/snippet}
          </SettingRow>
        </fieldset>
      </SettingsSection>
    </div>
  </FormSheet>
{/if}
