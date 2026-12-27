<script lang="ts">
import { snapshotWriter } from '#lib/snapshot-policy.js'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import { resolve } from '$app/paths'
import { useQueryClient } from '@tanstack/svelte-query'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Collapsible from '#lib/components/ui/collapsible/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import { logicalModelOption } from '#lib/logical-model.js'
import { inputValue } from '#lib/utils.js'
import {
  audioRevisionAfterToggle,
  audioStateTone,
  buildAudioSavePayload,
  buildAudioTogglePayload,
  countConfiguredAdvancedSttParams,
  createAudioDraft,
  hasAudioDraftChanges,
  isAudioSavedBindingReady,
  normalizeAudioConfig,
  savedAudioBindingSignature,
  supportedThinkingLevel,
  validateAudioDraft,
  type AudioUnderstandingDraft,
} from '#lib/media-understanding.js'
import * as m from '#lib/paraglide/messages.js'
import type { AudioUnderstandingMode, MediaUnderstandingConfigView, ThinkingLevel } from '#lib/types.js'

interface Props {
  config: MediaUnderstandingConfigView['audio']
}

let { config }: Props = $props()

const writer = snapshotWriter(useQueryClient(), 'media-understanding-config', { detached: true })
const write = (action: () => Promise<MediaUnderstandingConfigView>) => writer.save('', action)
const advancedPanelId = 'media-audio-advanced-panel'

const saved = $derived(normalizeAudioConfig(config))
const savedBindingReady = $derived(isAudioSavedBindingReady(saved))

let draft = $state<AudioUnderstandingDraft>(untrack(() => createAudioDraft(config)))
let revision = untrack(() => config.revision)
let previousSaved = untrack(() => normalizeAudioConfig(config))
let previousSignature = untrack(() => savedAudioBindingSignature(previousSaved))

let advancedOpen = $state(false)
let toggleSaving = $state(false)
let toggleError = $state('')
let saving = $state(false)
let saveError = $state('')

// 服务端配置被外部刷新时，仅当草稿相对上一份已保存配置未改动才同步；即时启停只改 enabled，不清空旁边的草稿。
$effect.pre(() => {
  const nextSaved = saved
  const nextSignature = savedAudioBindingSignature(nextSaved)
  const nextRevision = config.revision
  untrack(() => {
    if (!hasAudioDraftChanges(previousSaved, draft)) {
      revision = nextRevision
      if (nextSignature !== previousSignature) draft = createAudioDraft(config)
    }
  })
  previousSaved = nextSaved
  previousSignature = nextSignature
})

const modeOptions = $derived<readonly SegmentedControlOption<AudioUnderstandingMode>[]>([
  { value: 'native_inference', label: m.media_understanding_audio_mode_native() },
  { value: 'stt_bridge', label: m.media_understanding_audio_mode_stt_bridge() },
])

const nativeModelOptions = $derived(saved.eligibleModels.map(logicalModelOption))
const sttRouteOptions = $derived(saved.eligibleSttRoutes.map(logicalModelOption))
const textModelOptions = $derived(saved.eligibleTextModels.map(logicalModelOption))

const selectedNativeModel = $derived(saved.eligibleModels.find((model) => model.id === draft.nativeModelId))
const selectedAnalysisModel = $derived(saved.eligibleTextModels.find((model) => model.id === draft.analysisModelId))
const validation = $derived(validateAudioDraft(saved, draft))
const configuredAdvancedCount = $derived(countConfiguredAdvancedSttParams(draft))

const statusLabel = $derived.by(() => {
  switch (saved.state) {
    case 'available':
      return m.media_understanding_state_available()
    case 'unavailable':
      return m.common_unavailable()
    default:
      return m.common_disabled_status()
  }
})

const showNativeThinkingRow = $derived(
  saved.eligibleModels.length > 0 && (!selectedNativeModel || selectedNativeModel.supported_thinking_levels.length > 0),
)
const showAnalysisThinkingRow = $derived(
  saved.eligibleTextModels.length > 0 &&
    (!selectedAnalysisModel || selectedAnalysisModel.supported_thinking_levels.length > 0),
)

const guard = new DraftGuard({ dirty: () => validation.hasChanges, busy: () => writer.writing.size > 0 })

function selectMode(nextMode: AudioUnderstandingMode): void {
  if (saving || nextMode === draft.mode) return
  draft.mode = nextMode
  saveError = ''
}

function selectNativeModel(value: string): void {
  draft.nativeModelId = value
  const model = saved.eligibleModels.find((candidate) => candidate.id === value)
  draft.nativeThinkingLevel = supportedThinkingLevel(model, draft.nativeThinkingLevel || null)
  saveError = ''
}

function selectNativeThinkingLevel(value?: string): void {
  draft.nativeThinkingLevel = selectedNativeModel?.supported_thinking_levels.includes(value as ThinkingLevel)
    ? (value as ThinkingLevel)
    : ''
  saveError = ''
}

function selectSttRoute(value: string): void {
  draft.sttRouteId = value
  saveError = ''
}

function selectAnalysisModel(value: string): void {
  draft.analysisModelId = value
  const model = saved.eligibleTextModels.find((candidate) => candidate.id === value)
  draft.analysisThinkingLevel = supportedThinkingLevel(model, draft.analysisThinkingLevel || null)
  saveError = ''
}

function selectAnalysisThinkingLevel(value?: string): void {
  draft.analysisThinkingLevel = selectedAnalysisModel?.supported_thinking_levels.includes(value as ThinkingLevel)
    ? (value as ThinkingLevel)
    : ''
  saveError = ''
}

function resetDraft(): void {
  revision = config.revision
  if (saving) return
  draft = createAudioDraft(config)
  saveError = ''
}

async function toggleEnabled(enabled: boolean): Promise<void> {
  if (writer.locked() || saving || toggleSaving || enabled === saved.enabled || (enabled && !savedBindingReady)) return
  toggleSaving = true
  toggleError = ''
  try {
    const input = buildAudioTogglePayload(saved, enabled)
    const base = config.revision
    const binding = savedAudioBindingSignature(saved)
    const view = await write(() => admin.mediaUnderstanding.update('audio', { ...input, revision: base }))
    revision = audioRevisionAfterToggle(revision, base, binding, view.audio)
  } catch (error) {
    toggleError = localizeBackendErrorMessage(error)
  } finally {
    toggleSaving = false
  }
}

async function save(): Promise<void> {
  if (writer.locked() || saving || toggleSaving || !validation.canSave) return
  saving = true
  saveError = ''
  try {
    const input = buildAudioSavePayload(saved, draft)
    const view = await write(() => admin.mediaUnderstanding.update('audio', { ...input, revision }))
    revision = view.audio.revision
    const nextSaved = normalizeAudioConfig(view.audio)
    previousSaved = nextSaved
    previousSignature = savedAudioBindingSignature(nextSaved)
    draft = createAudioDraft(view.audio)
    toast.success(m.media_understanding_settings_saved())
  } catch (error) {
    saveError = localizeBackendErrorMessage(error)
  } finally {
    saving = false
  }
}
</script>

<SettingsSection id="media-understanding-audio" title={m.media_understanding_audio_title()}>
  {#snippet action()}
    <StatusIndicator compact tone={audioStateTone(saved.state)} label={statusLabel} />
  {/snippet}

  <SettingRow
    title={m.media_understanding_audio_enable()}
    hint={m.media_understanding_audio_enable_help()}
    description={!saved.enabled && !savedBindingReady ? m.common_enable_requires_saved_settings() : undefined}
    layout="inline">
    {#snippet children({ titleId, descriptionId })}
      {#if toggleSaving}<Spinner />{/if}
      <Switch
        bind:checked={() => saved.enabled, (value: boolean) => void toggleEnabled(value)}
        disabled={writer.locked() || saving || toggleSaving || (!saved.enabled && !savedBindingReady)}
        aria-busy={toggleSaving}
        aria-labelledby={titleId}
        aria-describedby={descriptionId} />
    {/snippet}
  </SettingRow>

  <SettingRow title={m.media_understanding_audio_mode_title()} hint={m.media_understanding_audio_mode_help()}>
    {#snippet children({ titleId })}
      <SegmentedControl
        id="media-audio-mode"
        options={modeOptions}
        value={draft.mode}
        onValueChange={selectMode}
        ariaLabelledby={titleId}
        disabled={saving} />
    {/snippet}
  </SettingRow>

  {#if draft.mode === 'native_inference'}
    {#if saved.eligibleModels.length === 0 && !draft.nativeModelId}
      <SettingRow
        title={m.media_understanding_audio_model_title()}
        hint={m.media_understanding_model_role_help()}
        description={m.media_understanding_audio_add_logical_model()}>
        <Button variant="outline" size="sm" href={resolve('admin/models/new')}>{m.connect_add_a_model()}</Button>
      </SettingRow>
    {:else}
      <SettingRow
        title={m.media_understanding_audio_model_title()}
        hint={m.media_understanding_model_role_help()}
        labelFor="media-model-audio"
        layout="stacked"
        description={saved.eligibleModels.length === 0 ? m.media_understanding_audio_add_logical_model() : undefined}>
        <div class="flex w-full min-w-0 flex-col gap-1.5">
          <div class="flex w-full min-w-0 flex-wrap items-center gap-2 @min-[28rem]/setting-row:flex-nowrap">
            <SearchCombobox
              id="media-model-audio"
              class="w-full min-w-0 @min-[28rem]/setting-row:w-auto @min-[28rem]/setting-row:flex-1"
              value={draft.nativeModelId}
              options={nativeModelOptions}
              clearLabel={m.model_editor_clear_selected_model()}
              placeholder={m.media_understanding_select_model()}
              emptyText={m.common_no_matching_models()}
              disabled={saving}
              onValueChange={selectNativeModel} />
            {#if saved.eligibleModels.length === 0}
              <Button variant="outline" size="sm" class="shrink-0" href={resolve('admin/models/new')}>
                {m.connect_add_a_model()}
              </Button>
            {/if}
          </div>
          {#if validation.modelUnavailable}
            <Field.Error>{m.media_understanding_audio_model_unavailable_inline()}</Field.Error>
          {/if}
        </div>
      </SettingRow>
    {/if}

    {#if showNativeThinkingRow}
      <SettingRow
        title={m.media_understanding_thinking_level_label()}
        labelFor="media-thinking-level-audio"
        controlSize="setting">
        <Select.Root
          type="single"
          value={draft.nativeThinkingLevel}
          disabled={saving || !selectedNativeModel}
          onValueChange={selectNativeThinkingLevel}>
          <Select.Trigger id="media-thinking-level-audio" class="w-full">
            {draft.nativeThinkingLevel || m.media_understanding_select_thinking_level()}
          </Select.Trigger>
          <Select.Content>
            <Select.Group>
              {#each selectedNativeModel?.supported_thinking_levels ?? [] as level (level)}
                <Select.Item value={level} label={level}>{level}</Select.Item>
              {/each}
            </Select.Group>
          </Select.Content>
        </Select.Root>
      </SettingRow>
      {#if validation.thinkingLevelUnavailable}
        <div class="px-4 pb-2.5">
          <Field.Error>{m.media_understanding_audio_thinking_level_unavailable_inline()}</Field.Error>
        </div>
      {/if}
    {/if}
  {:else}
    {#if saved.eligibleSttRoutes.length === 0 && !draft.sttRouteId}
      <SettingRow
        title={m.media_understanding_audio_stt_route_title()}
        hint={m.media_understanding_audio_stt_route_help()}
        description={m.media_understanding_audio_add_stt_route()}>
        <Button variant="outline" size="sm" href={resolve('admin/models/new')}>{m.connect_add_a_model()}</Button>
      </SettingRow>
    {:else}
      <SettingRow
        title={m.media_understanding_audio_stt_route_title()}
        hint={m.media_understanding_audio_stt_route_help()}
        labelFor="media-stt-route-audio"
        layout="stacked"
        description={saved.eligibleSttRoutes.length === 0 ? m.media_understanding_audio_add_stt_route() : undefined}>
        <div class="flex w-full min-w-0 flex-col gap-1.5">
          <div class="flex w-full min-w-0 flex-wrap items-center gap-2 @min-[28rem]/setting-row:flex-nowrap">
            <SearchCombobox
              id="media-stt-route-audio"
              class="w-full min-w-0 @min-[28rem]/setting-row:w-auto @min-[28rem]/setting-row:flex-1"
              value={draft.sttRouteId}
              options={sttRouteOptions}
              clearLabel={m.media_understanding_audio_clear_stt_route()}
              placeholder={m.media_understanding_audio_select_stt_route()}
              emptyText={m.media_understanding_audio_no_matching_stt_routes()}
              disabled={saving}
              onValueChange={selectSttRoute} />
            {#if saved.eligibleSttRoutes.length === 0}
              <Button variant="outline" size="sm" class="shrink-0" href={resolve('admin/models/new')}>
                {m.connect_add_a_model()}
              </Button>
            {/if}
          </div>
          {#if validation.sttRouteUnavailable}
            <Field.Error>{m.media_understanding_audio_stt_route_unavailable_inline()}</Field.Error>
          {/if}
        </div>
      </SettingRow>
    {/if}

    {#if saved.eligibleTextModels.length === 0 && !draft.analysisModelId}
      <SettingRow
        title={m.media_understanding_audio_analysis_model_title()}
        hint={m.media_understanding_audio_analysis_model_help()}
        description={m.media_understanding_audio_add_text_model()}>
        <Button variant="outline" size="sm" href={resolve('admin/models/new')}>{m.connect_add_a_model()}</Button>
      </SettingRow>
    {:else}
      <SettingRow
        title={m.media_understanding_audio_analysis_model_title()}
        hint={m.media_understanding_audio_analysis_model_help()}
        labelFor="media-analysis-model-audio"
        layout="stacked"
        description={saved.eligibleTextModels.length === 0 ? m.media_understanding_audio_add_text_model() : undefined}>
        <div class="flex w-full min-w-0 flex-col gap-1.5">
          <div class="flex w-full min-w-0 flex-wrap items-center gap-2 @min-[28rem]/setting-row:flex-nowrap">
            <SearchCombobox
              id="media-analysis-model-audio"
              class="w-full min-w-0 @min-[28rem]/setting-row:w-auto @min-[28rem]/setting-row:flex-1"
              value={draft.analysisModelId}
              options={textModelOptions}
              clearLabel={m.model_editor_clear_selected_model()}
              placeholder={m.media_understanding_audio_select_analysis_model()}
              emptyText={m.common_no_matching_models()}
              disabled={saving}
              onValueChange={selectAnalysisModel} />
            {#if saved.eligibleTextModels.length === 0}
              <Button variant="outline" size="sm" class="shrink-0" href={resolve('admin/models/new')}>
                {m.connect_add_a_model()}
              </Button>
            {/if}
          </div>
          {#if validation.modelUnavailable}
            <Field.Error>{m.media_understanding_audio_model_unavailable_inline()}</Field.Error>
          {/if}
        </div>
      </SettingRow>
    {/if}

    {#if showAnalysisThinkingRow}
      <SettingRow
        title={m.media_understanding_thinking_level_label()}
        labelFor="media-thinking-level-audio"
        controlSize="setting">
        <Select.Root
          type="single"
          value={draft.analysisThinkingLevel}
          disabled={saving || !selectedAnalysisModel}
          onValueChange={selectAnalysisThinkingLevel}>
          <Select.Trigger id="media-thinking-level-audio" class="w-full">
            {draft.analysisThinkingLevel || m.media_understanding_select_thinking_level()}
          </Select.Trigger>
          <Select.Content>
            <Select.Group>
              {#each selectedAnalysisModel?.supported_thinking_levels ?? [] as level (level)}
                <Select.Item value={level} label={level}>{level}</Select.Item>
              {/each}
            </Select.Group>
          </Select.Content>
        </Select.Root>
      </SettingRow>
      {#if validation.thinkingLevelUnavailable}
        <div class="px-4 pb-2.5">
          <Field.Error>{m.media_understanding_audio_thinking_level_unavailable_inline()}</Field.Error>
        </div>
      {/if}
    {/if}

    <Collapsible.Root
      bind:open={() => advancedOpen || validation.durationInvalid, (open) => (advancedOpen = open)}
      class="w-full min-w-0 border-t border-border/60">
      <Collapsible.Trigger
        type="button"
        aria-expanded={advancedOpen || validation.durationInvalid}
        aria-controls={advancedPanelId}
        class="group/advanced flex min-h-11 w-full items-center justify-between gap-3 px-4 py-2.5 text-left text-[0.8125rem] font-medium text-muted-foreground motion-safe:transition-colors motion-safe:duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] hover:bg-muted/35 hover:text-foreground dark:hover:bg-muted/20">
        <span class="flex min-w-0 items-center gap-2">
          <ChevronRightIcon
            class="size-4 shrink-0 motion-safe:transition-transform motion-safe:duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] group-data-[state=open]/advanced:rotate-90"
            aria-hidden="true" />
          <span>{m.media_understanding_audio_advanced_title()}</span>
        </span>
        {#if configuredAdvancedCount > 0}
          <span class="font-technical text-xs text-muted-foreground tabular-nums">
            {m.media_understanding_audio_advanced_configured({ count: configuredAdvancedCount })}
          </span>
        {/if}
      </Collapsible.Trigger>
      <Collapsible.Content
        id={advancedPanelId}
        class="rounded-b-lg border-t border-border/40 bg-muted/15 dark:bg-muted/10">
        <SettingRow
          nested
          title={m.media_understanding_audio_default_language_label()}
          hint={m.media_understanding_audio_default_language_help()}
          labelFor="media-audio-default-language"
          controlSize="setting">
          <Input
            id="media-audio-default-language"
            class="w-full bg-background/80 font-technical dark:bg-background/50"
            placeholder={m.media_understanding_audio_default_language_placeholder()}
            autocomplete="off"
            spellcheck={false}
            disabled={saving}
            bind:value={draft.defaultLanguage}
            oninput={() => (saveError = '')} />
        </SettingRow>

        <SettingRow
          nested
          title={m.media_understanding_audio_max_duration_label()}
          hint={m.media_understanding_audio_max_duration_help()}
          labelFor="media-audio-max-duration"
          controlSize="number">
          <InputGroup.Root
            class="w-28 bg-background/80 dark:bg-background/50"
            data-invalid={validation.durationInvalid ? 'true' : undefined}>
            <InputGroup.Input
              id="media-audio-max-duration"
              type="number"
              inputmode="numeric"
              min="1"
              step="1"
              class="font-technical"
              placeholder={m.media_understanding_audio_max_duration_placeholder()}
              aria-invalid={validation.durationInvalid}
              aria-describedby={validation.durationInvalid ? 'media-audio-max-duration-error' : undefined}
              disabled={saving}
              value={draft.maxAudioDurationSecText}
              oninput={(event: Event) => {
                draft.maxAudioDurationSecText = inputValue(event)
                saveError = ''
              }} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">s</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
        </SettingRow>
        {#if validation.durationInvalid}
          <div class="px-4 pb-2.5 ps-8">
            <Field.Error id="media-audio-max-duration-error">
              {m.media_understanding_audio_max_duration_invalid()}
            </Field.Error>
          </div>
        {/if}

        <SettingRow
          nested
          layout="stacked"
          title={m.media_understanding_audio_default_prompt_label()}
          hint={m.media_understanding_audio_default_prompt_help()}
          labelFor="media-audio-default-prompt">
          <Textarea
            id="media-audio-default-prompt"
            rows={2}
            class="min-h-16 bg-background/80 dark:bg-background/50"
            placeholder={m.media_understanding_audio_default_prompt_placeholder()}
            disabled={saving}
            bind:value={draft.defaultPrompt}
            oninput={() => (saveError = '')} />
        </SettingRow>
      </Collapsible.Content>
    </Collapsible.Root>
  {/if}

  {#if toggleError || saved.state === 'unavailable'}
    <div class="flex flex-col gap-3 border-t border-border/60 px-4 py-3">
      {#if toggleError}
        <Alert.Root variant="destructive" role="alert"><Alert.Description>{toggleError}</Alert.Description></Alert.Root>
      {/if}
      {#if saved.state === 'unavailable'}
        <Alert.Root variant="warning" role="status">
          <Alert.Description>
            {saved.mode === 'stt_bridge'
              ? m.media_understanding_audio_stt_saved_unavailable()
              : m.media_understanding_saved_unavailable()}
          </Alert.Description>
        </Alert.Root>
      {/if}
    </div>
  {/if}

  {#if validation.hasChanges || saveError}
    <div class="flex flex-col gap-3 rounded-b-lg border-t border-border/60 bg-muted/20 px-4 py-3 dark:bg-muted/15">
      {#if saveError}
        <Alert.Root variant="destructive" role="alert">
          <Alert.Description>{saveError}</Alert.Description>
        </Alert.Root>
      {/if}
      {#if validation.hasChanges && saved.enabled && !validation.valid && !validation.durationInvalid}
        <p class="text-xs leading-normal text-muted-foreground" role="status">
          {draft.mode === 'stt_bridge'
            ? m.media_understanding_audio_complete_stt_while_enabled()
            : m.media_understanding_audio_complete_native_while_enabled()}
        </p>
      {/if}
      <div class="flex flex-wrap items-center justify-between gap-3">
        {#if validation.hasChanges}
          <StatusIndicator compact tone="warning" label={m.media_understanding_unsaved_changes()} />
        {:else}
          <span></span>
        {/if}
        <div class="ms-auto flex items-center gap-2">
          <Button type="button" variant="outline" size="sm" disabled={saving} onclick={() => guard.request(resetDraft)}>
            {m.common_cancel()}
          </Button>
          <Button
            type="button"
            size="sm"
            disabled={writer.locked() || saving || toggleSaving || !validation.canSave}
            aria-busy={saving}
            onclick={save}>
            {#if saving}<Spinner data-icon="inline-start" />{/if}{m.media_understanding_audio_save_settings()}
          </Button>
        </div>
      </div>
    </div>
  {/if}
</SettingsSection>

<DraftDiscardDialog {guard} />
