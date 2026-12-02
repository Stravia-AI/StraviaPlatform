<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import PlusIcon from '@lucide/svelte/icons/plus'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import type { WorkerDetailView, WorkerModelInventoryItem, WorkerModelSelectionPolicy } from '#lib/types/worker.js'
import {
  parseTtsDefaults,
  serializeTtsDefaults,
  validateVoiceAliasRows,
  type VoiceAliasRow,
} from '#lib/worker-models-workspace.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  open?: boolean
  worker: WorkerDetailView
  model: WorkerModelInventoryItem | null
  onSaved?: (updated: WorkerModelInventoryItem) => void
}

let { open = $bindable(false), worker, model, onSaved }: Props = $props()

const queryClient = useQueryClient()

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
let syncedModelIdentity = ''
let syncedUpdatedAt: number | null = null

const baseline = new DraftBaseline(() => form)
const guard = new DraftGuard({ dirty: () => Boolean(open && model && baseline.dirty), busy: () => saving })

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
  if (model.updated_at !== syncedUpdatedAt && !baseline.dirty && !saving) {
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
  if (!model) return false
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

async function handleSave(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (!model || saving || validationError) return

  saving = true
  saveError = ''
  try {
    const defaultsJson = serializeTtsDefaults(
      {
        defaultVoice: form.defaultVoice,
        voiceAliases: form.voiceAliases,
        fallbackUnknownVoiceToDefault: form.fallbackUnknownVoiceToDefault,
      },
      model.defaults_json,
    )
    const trimmedName = form.displayName.trim()
    const updated = await admin.workers.models.update(worker.id, model.engine_id, model.model_id, {
      display_name: trimmedName ? trimmedName : null,
      selection_policy: form.selectionPolicy,
      defaults_json: defaultsJson,
    })
    queryClient.setQueryData<WorkerModelInventoryItem[]>(['worker-models', worker.id], (current) =>
      current
        ? current.map((item) =>
            item.engine_id === updated.engine_id && item.model_id === updated.model_id ? updated : item,
          )
        : [updated],
    )
    await queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] })
    baseline.reset()
    toast.success(m.workers_models_config_saved({ name: updated.display_name?.trim() || updated.model_id }))
    open = false
    onSaved?.(updated)
  } catch (error) {
    saveError = localizeBackendErrorMessage(error)
  } finally {
    saving = false
  }
}
</script>

<Sheet.Root bind:open={() => open, guard.openChange((next) => (open = next))}>
  <Sheet.Content
    side="right"
    data-slot="worker-model-config-sheet"
    class="route-overlay-content w-full! gap-0 overflow-hidden p-0 sm:max-w-[40rem]!"
    locked={guard.busy}
    closeLabel={m.common_close()}>
    <Sheet.Header class="border-b">
      <Sheet.Title>{m.workers_models_config_title()}</Sheet.Title>
      {#if model}
        <div class="mt-1 flex flex-wrap items-center gap-2">
          <Badge variant="outline" class="font-technical text-[11px]">{model.engine_id}</Badge>
          <TechnicalValue value={model.model_id} copyable class="text-muted-foreground" />
        </div>
      {/if}
    </Sheet.Header>

    {#if model}
      <form id="worker-model-config-form" class="route-overlay-form" onsubmit={handleSave}>
        <div class="route-overlay-body flex flex-col gap-8">
          <SettingsSection id="worker-model-general" title={m.workers_models_config_general_section()}>
            <fieldset class="m-0 border-0 p-0" disabled={saving}>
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
            title={isTtsCapable
              ? m.workers_models_config_tts_section()
              : m.workers_models_config_voice_defaults_section()}>
            <fieldset class="m-0 border-0 p-0" disabled={saving}>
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

          {#if validationError}
            <p class="text-sm text-destructive" role="alert">{validationError}</p>
          {/if}
          {#if saveError}
            <p class="text-sm text-destructive" role="alert">{saveError}</p>
          {/if}
        </div>

        <Sheet.Footer class="route-overlay-footer flex-row! flex-wrap items-center justify-end gap-2 border-t">
          <Button
            type="button"
            variant="outline"
            disabled={saving}
            onclick={() =>
              guard.request(() => {
                open = false
              })}>
            {m.common_cancel()}
          </Button>
          <Button type="submit" disabled={saving || Boolean(validationError) || !baseline.dirty}>
            {#if saving}<Spinner data-icon="inline-start" />{/if}
            {m.workers_save_settings()}
          </Button>
        </Sheet.Footer>
      </form>
    {/if}
  </Sheet.Content>
</Sheet.Root>

<DraftDiscardDialog {guard} />
