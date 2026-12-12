<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'

import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, sortLogicalModels } from '#lib/logical-model.js'
import type {
  AudioUnderstandingMode,
  EffectiveProjectConfigView,
  FeatureOverrideMode,
  Project,
  ThinkingLevel,
} from '#lib/types.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import MediaGenerationModelList from '#lib/components/media-generation-model-list.svelte'
import { localizeMediaGenerationValidation } from '#lib/media-generation.js'
import ProjectFeatureCenter from '#lib/components/project-feature-center.svelte'
import ProjectRedactionSection from '#lib/components/project-redaction-section.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Card from '#lib/components/ui/card/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  project: Project
  capabilities: string[]
  feature?: string
}

let { project, capabilities, feature }: Props = $props()

const queryClient = useQueryClient()

const effectiveQuery = createQuery(() => ({
  queryKey: ['project-effective-config', project.id],
  // Global template changes can affect every inheriting project between visits.
  staleTime: 0,
  queryFn: () => admin.projects.effectiveConfig(project.id),
  enabled: Boolean(project.id),
}))
const externalSearchRoutesQuery = createQuery(() => ({
  queryKey: ['web-search-external-routes'],
  queryFn: admin.webSearch.externalRoutes,
  enabled: feature === 'web-search',
}))
const eligibleImageGenRoutesQuery = createQuery(() => ({
  queryKey: ['media-generation-eligible-routes', 'image'],
  queryFn: () => admin.mediaGeneration.eligibleRoutes('image'),
  enabled: feature === 'media-generation',
}))
const eligibleSpeechGenRoutesQuery = createQuery(() => ({
  queryKey: ['media-generation-eligible-routes', 'speech'],
  queryFn: () => admin.mediaGeneration.eligibleRoutes('speech'),
  enabled: feature === 'media-generation',
}))

const effective = $derived(effectiveQuery.data)
const externalSearchRoutes = $derived(sortLogicalModels(externalSearchRoutesQuery.data ?? []))
const eligibleImageGenRoutes = $derived(eligibleImageGenRoutesQuery.data ?? [])
const eligibleSpeechGenRoutes = $derived(eligibleSpeechGenRoutesQuery.data ?? [])

// Draft states synced per card from server snapshot so saving one card
// never wipes unsaved drafts in sibling cards.
let syncedProjectId = $state('')
let syncedWsKey = $state('')
let syncedMuImgKey = $state('')
let syncedMuAudKey = $state('')
let syncedMgImgKey = $state('')
let syncedMgSpeechKey = $state('')

// Web Search draft
let wsMode = $state<FeatureOverrideMode>('inherit')
let wsEnabled = $state(false)
let wsRouteId = $state('')
let wsSaving = $state(false)

// Media Understanding - Image draft
let muImgMode = $state<FeatureOverrideMode>('inherit')
let muImgEnabled = $state(false)
let muImgModelId = $state('')
let muImgThinking = $state<ThinkingLevel | ''>('')
let muImgSaving = $state(false)

// Media Understanding - Audio draft
let muAudMode = $state<FeatureOverrideMode>('inherit')
let muAudEnabled = $state(false)
let muAudExecMode = $state<AudioUnderstandingMode>('native_inference')
let muAudModelId = $state('')
let muAudThinking = $state<ThinkingLevel | ''>('')
let muAudSttRouteId = $state('')
let muAudDefaultLanguage = $state('')
let muAudDefaultPrompt = $state('')
let muAudMaxDuration = $state<string | number | null>('')
let muAudSaving = $state(false)

// Media Generation - Image draft
let mgImgMode = $state<FeatureOverrideMode>('inherit')
let mgImgEnabled = $state(false)
let mgImgSaving = $state(false)

// Media Generation - Speech draft
let mgSpeechMode = $state<FeatureOverrideMode>('inherit')
let mgSpeechEnabled = $state(false)
let mgSpeechSaving = $state(false)

const wsBaseline = new DraftBaseline(() => [wsMode, wsEnabled, wsRouteId])
const muImgBaseline = new DraftBaseline(() => [muImgMode, muImgEnabled, muImgModelId, muImgThinking])
const muAudBaseline = new DraftBaseline(() => [
  muAudMode,
  muAudEnabled,
  muAudExecMode,
  muAudModelId,
  muAudThinking,
  muAudSttRouteId,
  muAudDefaultLanguage,
  muAudDefaultPrompt,
  muAudMaxDuration,
])
const mgImgBaseline = new DraftBaseline(() => [mgImgMode, mgImgEnabled])
const mgSpeechBaseline = new DraftBaseline(() => [mgSpeechMode, mgSpeechEnabled])
const guard = new DraftGuard({
  dirty: () =>
    wsBaseline.dirty || muImgBaseline.dirty || muAudBaseline.dirty || mgImgBaseline.dirty || mgSpeechBaseline.dirty,
  busy: () => wsSaving || muImgSaving || muAudSaving || mgImgSaving || mgSpeechSaving,
})

type CapabilityCard = 'web_search' | 'mu_image' | 'mu_audio' | 'mg_image' | 'mg_speech'

function syncWebSearch(view: EffectiveProjectConfigView): void {
  wsMode = view.web_search.mode
  wsEnabled = view.web_search.effective.enabled
  wsRouteId = view.web_search.effective.backend?.route_id ?? ''
  syncedWsKey = `${view.project_id}:${JSON.stringify(view.web_search)}`
  wsBaseline.reset()
}

function syncMediaUnderstandingImage(view: EffectiveProjectConfigView): void {
  muImgMode = view.media_understanding.image.mode
  muImgEnabled = view.media_understanding.image.effective.enabled
  muImgModelId = view.media_understanding.image.effective.model_id ?? ''
  muImgThinking = view.media_understanding.image.effective.thinking_level ?? ''
  syncedMuImgKey = `${view.project_id}:${JSON.stringify(view.media_understanding.image)}`
  muImgBaseline.reset()
}

function syncMediaUnderstandingAudio(view: EffectiveProjectConfigView): void {
  muAudMode = view.media_understanding.audio.mode
  muAudEnabled = view.media_understanding.audio.effective.enabled
  muAudExecMode = view.media_understanding.audio.effective.mode ?? 'native_inference'
  muAudModelId = view.media_understanding.audio.effective.model_id ?? ''
  muAudThinking = view.media_understanding.audio.effective.thinking_level ?? ''
  muAudSttRouteId = view.media_understanding.audio.effective.stt_route_id ?? ''
  muAudDefaultLanguage = view.media_understanding.audio.effective.default_language ?? ''
  muAudDefaultPrompt = view.media_understanding.audio.effective.default_prompt ?? ''
  muAudMaxDuration =
    view.media_understanding.audio.effective.max_audio_duration_sec != null
      ? String(view.media_understanding.audio.effective.max_audio_duration_sec)
      : ''
  syncedMuAudKey = `${view.project_id}:${JSON.stringify(view.media_understanding.audio)}`
  muAudBaseline.reset()
}

function syncMediaGenerationImage(view: EffectiveProjectConfigView): void {
  mgImgMode = view.media_generation.image.mode
  mgImgEnabled = view.media_generation.image.effective.enabled
  syncedMgImgKey = `${view.project_id}:${JSON.stringify(view.media_generation.image)}`
  mgImgBaseline.reset()
}

function syncMediaGenerationSpeech(view: EffectiveProjectConfigView): void {
  mgSpeechMode = view.media_generation.speech.mode
  mgSpeechEnabled = view.media_generation.speech.effective.enabled
  syncedMgSpeechKey = `${view.project_id}:${JSON.stringify(view.media_generation.speech)}`
  mgSpeechBaseline.reset()
}

$effect(() => {
  if (!effective) return
  const switchedProject = effective.project_id !== syncedProjectId
  if (switchedProject) {
    syncedProjectId = effective.project_id
    syncWebSearch(effective)
    syncMediaUnderstandingImage(effective)
    syncMediaUnderstandingAudio(effective)
    syncMediaGenerationImage(effective)
    syncMediaGenerationSpeech(effective)
    return
  }
  const wsKey = `${effective.project_id}:${JSON.stringify(effective.web_search)}`
  if (wsKey !== syncedWsKey) syncWebSearch(effective)
  const muImgKey = `${effective.project_id}:${JSON.stringify(effective.media_understanding.image)}`
  if (muImgKey !== syncedMuImgKey) syncMediaUnderstandingImage(effective)
  const muAudKey = `${effective.project_id}:${JSON.stringify(effective.media_understanding.audio)}`
  if (muAudKey !== syncedMuAudKey) syncMediaUnderstandingAudio(effective)
  const mgImgKey = `${effective.project_id}:${JSON.stringify(effective.media_generation.image)}`
  if (mgImgKey !== syncedMgImgKey) syncMediaGenerationImage(effective)
  const mgSpeechKey = `${effective.project_id}:${JSON.stringify(effective.media_generation.speech)}`
  if (mgSpeechKey !== syncedMgSpeechKey) syncMediaGenerationSpeech(effective)
})

const imageUnderstandingModels = $derived(effective?.media_understanding.image.effective.eligible_models ?? [])
const selectedImageModel = $derived(imageUnderstandingModels.find((item) => item.id === muImgModelId))
const imageThinkingLevels = $derived(selectedImageModel?.supported_thinking_levels ?? [])

const audioUnderstandingModels = $derived(
  muAudExecMode === 'stt_bridge'
    ? (effective?.media_understanding.audio.effective.eligible_text_models ?? [])
    : (effective?.media_understanding.audio.effective.eligible_models ?? []),
)
const selectedAudioModel = $derived(audioUnderstandingModels.find((item) => item.id === muAudModelId))
const audioThinkingLevels = $derived(selectedAudioModel?.supported_thinking_levels ?? [])
const eligibleSttRoutes = $derived(effective?.media_understanding.audio.effective.eligible_stt_routes ?? [])

async function applyUpdated(card: CapabilityCard, next: EffectiveProjectConfigView): Promise<void> {
  if (card === 'web_search') syncWebSearch(next)
  else if (card === 'mu_image') syncMediaUnderstandingImage(next)
  else if (card === 'mu_audio') syncMediaUnderstandingAudio(next)
  else if (card === 'mg_image') syncMediaGenerationImage(next)
  else if (card === 'mg_speech') syncMediaGenerationSpeech(next)
  queryClient.setQueryData(['project-effective-config', project.id], next)
  await queryClient.invalidateQueries({ queryKey: ['project', project.id] })
}

async function saveWebSearch(): Promise<void> {
  if (wsSaving) return
  wsSaving = true
  try {
    const payload =
      wsMode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({
            mode: 'override',
            config: {
              enabled: wsEnabled,
              backend: wsRouteId.trim() ? { kind: 'external' as const, route_id: wsRouteId.trim() } : null,
            },
          } as const)
    const updated = await admin.projects.features.updateWebSearch(project.id, payload)
    await applyUpdated('web_search', updated)
    toast.success(m.projects_features_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    wsSaving = false
  }
}

async function saveMediaUnderstandingImage(): Promise<void> {
  if (muImgSaving) return
  muImgSaving = true
  try {
    const payload =
      muImgMode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({
            mode: 'override',
            config: {
              enabled: muImgEnabled,
              model_id: muImgModelId.trim() || null,
              thinking_level: muImgThinking || null,
            },
          } as const)
    const updated = await admin.projects.features.updateMediaUnderstandingImage(project.id, payload)
    await applyUpdated('mu_image', updated)
    toast.success(m.projects_features_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    muImgSaving = false
  }
}

async function saveMediaUnderstandingAudio(): Promise<void> {
  if (muAudSaving) return
  muAudSaving = true
  try {
    const maxDurationText = String(muAudMaxDuration ?? '').trim()
    const parsedMaxDuration = maxDurationText ? Number(maxDurationText) : null
    if (
      muAudMode === 'override' &&
      parsedMaxDuration !== null &&
      (!Number.isInteger(parsedMaxDuration) || parsedMaxDuration <= 0)
    ) {
      toast.error(m.projects_features_invalid_duration())
      return
    }
    const payload =
      muAudMode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({
            mode: 'override',
            config: {
              enabled: muAudEnabled,
              model_id: muAudModelId.trim() || null,
              thinking_level: muAudThinking || null,
              mode: muAudExecMode,
              stt_route_id: muAudExecMode === 'stt_bridge' ? muAudSttRouteId.trim() || null : null,
              default_language: muAudDefaultLanguage.trim() || null,
              default_prompt: muAudDefaultPrompt.trim() || null,
              max_audio_duration_sec: parsedMaxDuration,
            },
          } as const)
    const updated = await admin.projects.features.updateMediaUnderstandingAudio(project.id, payload)
    await applyUpdated('mu_audio', updated)
    toast.success(m.projects_features_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    muAudSaving = false
  }
}

async function saveMediaGenerationImage(): Promise<void> {
  if (mgImgSaving) return
  mgImgSaving = true
  try {
    const payload =
      mgImgMode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({ mode: 'override', config: { enabled: mgImgEnabled } } as const)
    const updated = await admin.projects.features.updateMediaGenerationImage(project.id, payload)
    await applyUpdated('mg_image', updated)
    toast.success(m.projects_features_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    mgImgSaving = false
  }
}

async function saveMediaGenerationSpeech(): Promise<void> {
  if (mgSpeechSaving) return
  mgSpeechSaving = true
  try {
    const payload =
      mgSpeechMode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({ mode: 'override', config: { enabled: mgSpeechEnabled } } as const)
    const updated = await admin.projects.features.updateMediaGenerationSpeech(project.id, payload)
    await applyUpdated('mg_speech', updated)
    toast.success(m.projects_features_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    mgSpeechSaving = false
  }
}
</script>

<DraftDiscardDialog {guard} />

{#if effectiveQuery.isError}
  <RequestFailure
    title={m.projects_features_load_failed()}
    message={localizeBackendErrorMessage(effectiveQuery.error)}
    retry={() => effectiveQuery.refetch()}
    retrying={effectiveQuery.isFetching} />
{:else if effectiveQuery.isPending || !effective}
  <div class="space-y-4">
    <Skeleton class="h-44 w-full" />
    <Skeleton class="h-56 w-full" />
    <Skeleton class="h-44 w-full" />
  </div>
{:else}
  <div class="space-y-6">
    {#if feature === 'web-search'}
      <Card.Root>
        <Card.Header>
          <div class="flex flex-wrap items-center justify-between gap-3">
            <div>
              <Card.Title>{m.web_search_title()}</Card.Title>
              <Card.Description>{m.projects_features_web_search_description()}</Card.Description>
            </div>
            <div class="flex items-center gap-2">
              <Badge variant={effective.web_search.mode === 'override' ? 'default' : 'secondary'}>
                {effective.web_search.mode === 'override'
                  ? m.projects_features_mode_override()
                  : m.projects_features_mode_inherit()}
              </Badge>
              <StatusIndicator
                compact
                label={effective.web_search.effective.enabled ? m.common_enabled_status() : m.common_disabled_status()}
                tone={effective.web_search.effective.enabled ? 'healthy' : 'neutral'} />
            </div>
          </div>
        </Card.Header>
        <Card.Content class="space-y-4">
          <div class="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              size="sm"
              variant={wsMode === 'inherit' ? 'default' : 'outline'}
              onclick={() => (wsMode = 'inherit')}>
              {m.projects_features_mode_inherit()}
            </Button>
            <Button
              type="button"
              size="sm"
              variant={wsMode === 'override' ? 'default' : 'outline'}
              onclick={() => (wsMode = 'override')}>
              {m.projects_features_mode_override()}
            </Button>
          </div>

          {#if wsMode === 'inherit'}
            <p class="text-sm text-muted-foreground">
              {m.projects_features_inherit_summary({
                status:
                  (effective.web_search.global_enabled ?? effective.web_search.effective.enabled)
                    ? m.common_enabled_status()
                    : m.common_disabled_status(),
              })}
            </p>
          {:else}
            <div class="space-y-4 rounded-md border p-4">
              <div class="flex items-center justify-between gap-4">
                <div class="text-sm font-medium">{m.web_search_enable()}</div>
                <Switch bind:checked={wsEnabled} />
              </div>
              <Field.Field>
                <Field.Label for="proj-ws-route">{m.web_search_external_route()}</Field.Label>
                <select
                  id="proj-ws-route"
                  bind:value={wsRouteId}
                  class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-xs">
                  <option value="">{m.projects_features_select_route()}</option>
                  {#each externalSearchRoutes as route (route.model_id)}
                    <option value={route.model_id} disabled={!route.available}>
                      {effectiveModelDisplayName(route)}
                    </option>
                  {/each}
                </select>
              </Field.Field>
            </div>
          {/if}

          <div class="flex justify-end">
            <Button type="button" size="sm" disabled={wsSaving} onclick={saveWebSearch}>
              {m.common_save()}
            </Button>
          </div>

          <div>
            <ExtensionSlot
              slot="project-web-search:fetch-extensions"
              {capabilities}
              props={{ project, capabilities }} />
          </div>
        </Card.Content>
      </Card.Root>
    {:else if feature === 'media-understanding'}
      <Card.Root>
        <Card.Header>
          <Card.Title>{m.media_understanding_title()}</Card.Title>
          <Card.Description>{m.projects_features_media_understanding_description()}</Card.Description>
        </Card.Header>
        <Card.Content class="space-y-6">
          <!-- Image / Document Understanding -->
          <div class="space-y-4 rounded-md border p-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <h3 class="text-sm font-medium">{m.projects_features_media_image_title()}</h3>
              <div class="flex items-center gap-2">
                <Badge variant={effective.media_understanding.image.mode === 'override' ? 'default' : 'secondary'}>
                  {effective.media_understanding.image.mode === 'override'
                    ? m.projects_features_mode_override()
                    : m.projects_features_mode_inherit()}
                </Badge>
                <StatusIndicator
                  compact
                  label={effective.media_understanding.image.effective.enabled
                    ? m.common_enabled_status()
                    : m.common_disabled_status()}
                  tone={effective.media_understanding.image.effective.state === 'available' ? 'healthy' : 'neutral'} />
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                size="sm"
                variant={muImgMode === 'inherit' ? 'default' : 'outline'}
                onclick={() => (muImgMode = 'inherit')}>
                {m.projects_features_mode_inherit()}
              </Button>
              <Button
                type="button"
                size="sm"
                variant={muImgMode === 'override' ? 'default' : 'outline'}
                onclick={() => (muImgMode = 'override')}>
                {m.projects_features_mode_override()}
              </Button>
            </div>

            {#if muImgMode === 'inherit'}
              <p class="text-sm text-muted-foreground">
                {m.projects_features_inherit_summary({
                  status:
                    (effective.media_understanding.image.global_enabled ??
                    effective.media_understanding.image.effective.enabled)
                      ? m.common_enabled_status()
                      : m.common_disabled_status(),
                })}
              </p>
            {:else}
              <div class="space-y-4">
                <div class="flex items-center justify-between gap-4">
                  <div class="text-sm font-medium">{m.common_enabled_status()}</div>
                  <Switch bind:checked={muImgEnabled} />
                </div>
                <div class="grid gap-4 sm:grid-cols-2">
                  <Field.Field>
                    <Field.Label for="proj-mu-img-model">{m.projects_features_model_route()}</Field.Label>
                    <select
                      id="proj-mu-img-model"
                      bind:value={muImgModelId}
                      class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-xs">
                      <option value="">{m.projects_features_select_route()}</option>
                      {#each imageUnderstandingModels as model (model.id)}
                        <option value={model.id}>{model.display_name || model.model_id}</option>
                      {/each}
                    </select>
                  </Field.Field>
                  <Field.Field>
                    <Field.Label for="proj-mu-img-thinking">{m.projects_features_thinking_level()}</Field.Label>
                    <select
                      id="proj-mu-img-thinking"
                      bind:value={muImgThinking}
                      class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-xs">
                      <option value="">{m.projects_features_select_thinking()}</option>
                      {#each imageThinkingLevels as level (level)}
                        <option value={level}>{level}</option>
                      {/each}
                    </select>
                  </Field.Field>
                </div>
              </div>
            {/if}

            <div class="flex justify-end">
              <Button type="button" size="sm" disabled={muImgSaving} onclick={saveMediaUnderstandingImage}>
                {m.common_save()}
              </Button>
            </div>
          </div>

          <!-- Audio Understanding -->
          <div class="space-y-4 rounded-md border p-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <h3 class="text-sm font-medium">{m.projects_features_media_audio_title()}</h3>
              <div class="flex items-center gap-2">
                <Badge variant={effective.media_understanding.audio.mode === 'override' ? 'default' : 'secondary'}>
                  {effective.media_understanding.audio.mode === 'override'
                    ? m.projects_features_mode_override()
                    : m.projects_features_mode_inherit()}
                </Badge>
                <StatusIndicator
                  compact
                  label={effective.media_understanding.audio.effective.enabled
                    ? m.common_enabled_status()
                    : m.common_disabled_status()}
                  tone={effective.media_understanding.audio.effective.state === 'available' ? 'healthy' : 'neutral'} />
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                size="sm"
                variant={muAudMode === 'inherit' ? 'default' : 'outline'}
                onclick={() => (muAudMode = 'inherit')}>
                {m.projects_features_mode_inherit()}
              </Button>
              <Button
                type="button"
                size="sm"
                variant={muAudMode === 'override' ? 'default' : 'outline'}
                onclick={() => (muAudMode = 'override')}>
                {m.projects_features_mode_override()}
              </Button>
            </div>

            {#if muAudMode === 'inherit'}
              <p class="text-sm text-muted-foreground">
                {m.projects_features_inherit_summary({
                  status:
                    (effective.media_understanding.audio.global_enabled ??
                    effective.media_understanding.audio.effective.enabled)
                      ? m.common_enabled_status()
                      : m.common_disabled_status(),
                })}
              </p>
            {:else}
              <div class="space-y-4">
                <div class="flex items-center justify-between gap-4">
                  <div class="text-sm font-medium">{m.common_enabled_status()}</div>
                  <Switch bind:checked={muAudEnabled} />
                </div>

                <Field.Field>
                  <Field.Label for="proj-mu-aud-exec-mode">{m.projects_features_audio_mode()}</Field.Label>
                  <select
                    id="proj-mu-aud-exec-mode"
                    bind:value={muAudExecMode}
                    class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-xs">
                    <option value="native_inference">{m.projects_features_audio_mode_native()}</option>
                    <option value="stt_bridge">{m.projects_features_audio_mode_stt_bridge()}</option>
                  </select>
                </Field.Field>

                <div class="grid gap-4 sm:grid-cols-2">
                  <Field.Field>
                    <Field.Label for="proj-mu-aud-model">{m.projects_features_model_route()}</Field.Label>
                    <select
                      id="proj-mu-aud-model"
                      bind:value={muAudModelId}
                      class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-xs">
                      <option value="">{m.projects_features_select_route()}</option>
                      {#each audioUnderstandingModels as model (model.id)}
                        <option value={model.id}>{model.display_name || model.model_id}</option>
                      {/each}
                    </select>
                  </Field.Field>
                  <Field.Field>
                    <Field.Label for="proj-mu-aud-thinking">{m.projects_features_thinking_level()}</Field.Label>
                    <select
                      id="proj-mu-aud-thinking"
                      bind:value={muAudThinking}
                      class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-xs">
                      <option value="">{m.projects_features_select_thinking()}</option>
                      {#each audioThinkingLevels as level (level)}
                        <option value={level}>{level}</option>
                      {/each}
                    </select>
                  </Field.Field>
                </div>

                {#if muAudExecMode === 'stt_bridge'}
                  <div class="grid gap-4 sm:grid-cols-2">
                    <Field.Field>
                      <Field.Label for="proj-mu-aud-stt-route">{m.projects_features_stt_route()}</Field.Label>
                      <select
                        id="proj-mu-aud-stt-route"
                        bind:value={muAudSttRouteId}
                        class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-xs">
                        <option value="">{m.projects_features_select_route()}</option>
                        {#each eligibleSttRoutes as route (route.id)}
                          <option value={route.id}>{route.display_name || route.model_id}</option>
                        {/each}
                      </select>
                    </Field.Field>
                    <Field.Field>
                      <Field.Label for="proj-mu-aud-max-duration">
                        {m.projects_features_max_audio_duration()}
                      </Field.Label>
                      <Input id="proj-mu-aud-max-duration" type="number" min="1" bind:value={muAudMaxDuration} />
                    </Field.Field>
                  </div>
                  <div class="grid gap-4 sm:grid-cols-2">
                    <Field.Field>
                      <Field.Label for="proj-mu-aud-lang">{m.projects_features_default_language()}</Field.Label>
                      <Input id="proj-mu-aud-lang" bind:value={muAudDefaultLanguage} placeholder="zh / en" />
                    </Field.Field>
                    <Field.Field>
                      <Field.Label for="proj-mu-aud-prompt">{m.projects_features_default_prompt()}</Field.Label>
                      <Textarea id="proj-mu-aud-prompt" rows={2} bind:value={muAudDefaultPrompt} />
                    </Field.Field>
                  </div>
                {/if}
              </div>
            {/if}

            <div class="flex justify-end">
              <Button type="button" size="sm" disabled={muAudSaving} onclick={saveMediaUnderstandingAudio}>
                {m.common_save()}
              </Button>
            </div>
          </div>
        </Card.Content>
      </Card.Root>
    {:else if feature === 'media-generation'}
      <Card.Root>
        <Card.Header>
          <Card.Title>{m.media_generation_title()}</Card.Title>
          <Card.Description>{m.projects_features_media_generation_description()}</Card.Description>
        </Card.Header>
        <Card.Content class="space-y-6">
          <!-- Image Generation -->
          <div class="space-y-4 rounded-md border p-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <h3 class="text-sm font-medium">{m.projects_features_gen_image_title()}</h3>
              <div class="flex items-center gap-2">
                <Badge variant={effective.media_generation.image.mode === 'override' ? 'default' : 'secondary'}>
                  {effective.media_generation.image.mode === 'override'
                    ? m.projects_features_mode_override()
                    : m.projects_features_mode_inherit()}
                </Badge>
                <StatusIndicator
                  compact
                  label={effective.media_generation.image.effective.enabled
                    ? m.common_enabled_status()
                    : m.common_disabled_status()}
                  tone={eligibleImageGenRoutesQuery.isSuccess &&
                  eligibleImageGenRoutes.length > 0 &&
                  effective.media_generation.image.effective.enabled &&
                  effective.media_generation.image.validation.valid
                    ? 'healthy'
                    : 'neutral'} />
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                size="sm"
                variant={mgImgMode === 'inherit' ? 'default' : 'outline'}
                onclick={() => (mgImgMode = 'inherit')}>
                {m.projects_features_mode_inherit()}
              </Button>
              <Button
                type="button"
                size="sm"
                variant={mgImgMode === 'override' ? 'default' : 'outline'}
                onclick={() => (mgImgMode = 'override')}>
                {m.projects_features_mode_override()}
              </Button>
            </div>

            {#if mgImgMode === 'inherit'}
              <p class="text-sm text-muted-foreground">
                {m.projects_features_inherit_summary({
                  status:
                    (effective.media_generation.image.global_enabled ??
                    effective.media_generation.image.effective.enabled)
                      ? m.common_enabled_status()
                      : m.common_disabled_status(),
                })}
              </p>
            {:else}
              <div class="flex items-center justify-between gap-4">
                <div class="text-sm font-medium">{m.common_enabled_status()}</div>
                <Switch bind:checked={mgImgEnabled} />
              </div>
            {/if}

            <Field.Field>
              <Field.Label>{m.media_generation_image_route_title()}</Field.Label>
              {#if eligibleImageGenRoutesQuery.isSuccess && eligibleImageGenRoutes.length === 0}
                <div class="flex flex-col items-start gap-3">
                  <p class="text-sm text-muted-foreground" role="status">
                    {m.media_generation_image_no_eligible_routes()}
                  </p>
                  <Button type="button" variant="outline" size="sm" href={resolve('admin/models/new')}>
                    {m.connect_add_a_model()}
                  </Button>
                </div>
              {:else}
                <MediaGenerationModelList
                  kind="image"
                  routes={eligibleImageGenRoutes}
                  loading={eligibleImageGenRoutesQuery.isPending}
                  error={eligibleImageGenRoutesQuery.error}
                  retry={() => eligibleImageGenRoutesQuery.refetch()}
                  retrying={eligibleImageGenRoutesQuery.isFetching} />
              {/if}
            </Field.Field>

            {#if effective.media_generation.image.effective.enabled && !effective.media_generation.image.validation.valid}
              <Alert.Root variant="destructive">
                <Alert.Description>
                  {localizeMediaGenerationValidation('image', effective.media_generation.image.validation)}
                </Alert.Description>
              </Alert.Root>
            {/if}

            <div class="flex justify-end">
              <Button type="button" size="sm" disabled={mgImgSaving} onclick={saveMediaGenerationImage}>
                {m.common_save()}
              </Button>
            </div>
          </div>

          <!-- Speech Generation -->
          <div class="space-y-4 rounded-md border p-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <h3 class="text-sm font-medium">{m.projects_features_gen_speech_title()}</h3>
              <div class="flex items-center gap-2">
                <Badge variant={effective.media_generation.speech.mode === 'override' ? 'default' : 'secondary'}>
                  {effective.media_generation.speech.mode === 'override'
                    ? m.projects_features_mode_override()
                    : m.projects_features_mode_inherit()}
                </Badge>
                <StatusIndicator
                  compact
                  label={effective.media_generation.speech.effective.enabled
                    ? m.common_enabled_status()
                    : m.common_disabled_status()}
                  tone={eligibleSpeechGenRoutesQuery.isSuccess &&
                  eligibleSpeechGenRoutes.length > 0 &&
                  effective.media_generation.speech.effective.enabled &&
                  effective.media_generation.speech.validation.valid
                    ? 'healthy'
                    : 'neutral'} />
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                size="sm"
                variant={mgSpeechMode === 'inherit' ? 'default' : 'outline'}
                onclick={() => (mgSpeechMode = 'inherit')}>
                {m.projects_features_mode_inherit()}
              </Button>
              <Button
                type="button"
                size="sm"
                variant={mgSpeechMode === 'override' ? 'default' : 'outline'}
                onclick={() => (mgSpeechMode = 'override')}>
                {m.projects_features_mode_override()}
              </Button>
            </div>

            {#if mgSpeechMode === 'inherit'}
              <p class="text-sm text-muted-foreground">
                {m.projects_features_inherit_summary({
                  status:
                    (effective.media_generation.speech.global_enabled ??
                    effective.media_generation.speech.effective.enabled)
                      ? m.common_enabled_status()
                      : m.common_disabled_status(),
                })}
              </p>
            {:else}
              <div class="flex items-center justify-between gap-4">
                <div class="text-sm font-medium">{m.common_enabled_status()}</div>
                <Switch bind:checked={mgSpeechEnabled} />
              </div>
            {/if}

            <Field.Field>
              <Field.Label>{m.media_generation_speech_route_title()}</Field.Label>
              {#if eligibleSpeechGenRoutesQuery.isSuccess && eligibleSpeechGenRoutes.length === 0}
                <div class="flex flex-col items-start gap-3">
                  <p class="text-sm text-muted-foreground" role="status">
                    {m.media_generation_speech_no_eligible_routes()}
                  </p>
                  <Button type="button" variant="outline" size="sm" href={resolve('admin/models/new')}>
                    {m.connect_add_a_model()}
                  </Button>
                </div>
              {:else}
                <MediaGenerationModelList
                  kind="speech"
                  routes={eligibleSpeechGenRoutes}
                  loading={eligibleSpeechGenRoutesQuery.isPending}
                  error={eligibleSpeechGenRoutesQuery.error}
                  retry={() => eligibleSpeechGenRoutesQuery.refetch()}
                  retrying={eligibleSpeechGenRoutesQuery.isFetching} />
              {/if}
            </Field.Field>

            {#if effective.media_generation.speech.effective.enabled && !effective.media_generation.speech.validation.valid}
              <Alert.Root variant="destructive">
                <Alert.Description>
                  {localizeMediaGenerationValidation('speech', effective.media_generation.speech.validation)}
                </Alert.Description>
              </Alert.Root>
            {/if}

            <div class="flex justify-end">
              <Button type="button" size="sm" disabled={mgSpeechSaving} onclick={saveMediaGenerationSpeech}>
                {m.common_save()}
              </Button>
            </div>
          </div>
        </Card.Content>
      </Card.Root>
    {:else if feature === 'reversible-redaction'}
      <ProjectRedactionSection projectId={project.id} effective={effective.reversible_redaction} />
    {:else}
      <ProjectFeatureCenter {effective} />
    {/if}
  </div>
{/if}
