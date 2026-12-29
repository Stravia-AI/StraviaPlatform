<script lang="ts">
import { isCommitted, refreshSnapshots, snapshotStale } from '#lib/resource-writes.js'
import { snapshotWriter } from '#lib/snapshot-policy.js'
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'

import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { requireVisibleAudio } from '#lib/media-understanding.js'
import { admin } from '#lib/admin-client.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { logicalModelOption, sortLogicalModels } from '#lib/logical-model.js'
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
import ProjectFeatureSection from '#lib/components/project-feature-section.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  project: Project
  capabilities: string[]
  feature?: string
}

let { project, capabilities, feature }: Props = $props()

const queryClient = useQueryClient()
const web = snapshotWriter(queryClient, 'project-effective-config')
const webBusy = $derived(web.locked(project.id))

const effectiveQuery = createQuery(() => ({
  queryKey: ['project-effective-config', project.id],
  // Global template changes can affect every inheriting project between visits.
  staleTime: 0,
  queryFn: ({ queryKey }) => admin.projects.effectiveConfig(queryKey[1]),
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

const effective = $derived(effectiveQuery.data?.project_id === project.id ? effectiveQuery.data : undefined)
const cliEnabled = $derived(experimentalFeatures.isEnabled('stravia-cli'))
const externalSearchRoutes = $derived(sortLogicalModels(externalSearchRoutesQuery.data ?? []))
const eligibleImageGenRoutes = $derived(eligibleImageGenRoutesQuery.data ?? [])
const eligibleSpeechGenRoutes = $derived(eligibleSpeechGenRoutesQuery.data ?? [])

// 按能力同步服务端快照，保存一项时保留其他能力的未保存草稿。
let syncedProjectId = $state('')
let syncedWsKey = $state('')
let syncedFetchKey = $state('')
let syncedMuImgKey = $state('')
let syncedMuAudKey = $state('')
let syncedMgImgKey = $state('')
let syncedMgSpeechKey = $state('')

// Web Search draft
let wsMode = $state<FeatureOverrideMode>('inherit')
let wsEnabled = $state(false)
let wsRouteId = $state('')
const webSaving = $derived(web.writing.has(project.id))
let rebase = $state<{ id: string; card: CapabilityCard }>()

let fetchMode = $state<FeatureOverrideMode>('inherit')
let fetchEnabled = $state(false)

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
const fetchBaseline = new DraftBaseline(() => [fetchMode, fetchEnabled])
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
const verifyingCard = $derived(web.verifying.has(project.id) && rebase?.id === project.id ? rebase.card : undefined)
const guard = new DraftGuard({
  dirty: () =>
    (wsBaseline.dirty && verifyingCard !== 'web_search') ||
    (fetchBaseline.dirty && verifyingCard !== 'web_fetch') ||
    (muImgBaseline.dirty && verifyingCard !== 'mu_image') ||
    (muAudBaseline.dirty && verifyingCard !== 'mu_audio') ||
    (mgImgBaseline.dirty && verifyingCard !== 'mg_image') ||
    (mgSpeechBaseline.dirty && verifyingCard !== 'mg_speech'),
  busy: () => webSaving,
})

type CapabilityCard = 'web_search' | 'web_fetch' | 'mu_image' | 'mu_audio' | 'mg_image' | 'mg_speech'
const errors = $state<Partial<Record<CapabilityCard, string>>>({})

function syncWebFetch(view: EffectiveProjectConfigView): void {
  fetchMode = view.web_fetch.mode
  fetchEnabled = view.web_fetch.effective.enabled
  syncedFetchKey = `${view.project_id}:${JSON.stringify(view.web_fetch)}`
  fetchBaseline.reset()
}

function syncWebSearch(view: EffectiveProjectConfigView): void {
  wsMode = view.web_search.mode
  wsEnabled = view.web_search.effective.enabled
  wsRouteId = view.web_search.effective.backend?.route_id ?? ''
  syncedWsKey = `${view.project_id}:${JSON.stringify(view.web_search)}`
  wsBaseline.reset()
}

function syncMediaUnderstandingImage(view: EffectiveProjectConfigView): void {
  errors.mu_image = ''
  muImgMode = view.media_understanding.image.mode
  muImgEnabled = view.media_understanding.image.effective.enabled
  muImgModelId = view.media_understanding.image.effective.model_id ?? ''
  muImgThinking = view.media_understanding.image.effective.thinking_level ?? ''
  syncedMuImgKey = `${view.project_id}:${JSON.stringify(view.media_understanding.image)}`
  muImgBaseline.reset()
}

function syncMediaUnderstandingAudio(view: EffectiveProjectConfigView): void {
  errors.mu_audio = ''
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
  errors.mg_image = ''
  mgImgMode = view.media_generation.image.mode
  mgImgEnabled = view.media_generation.image.effective.enabled
  syncedMgImgKey = `${view.project_id}:${JSON.stringify(view.media_generation.image)}`
  mgImgBaseline.reset()
}

function syncMediaGenerationSpeech(view: EffectiveProjectConfigView): void {
  errors.mg_speech = ''
  mgSpeechMode = view.media_generation.speech.mode
  mgSpeechEnabled = view.media_generation.speech.effective.enabled
  syncedMgSpeechKey = `${view.project_id}:${JSON.stringify(view.media_generation.speech)}`
  mgSpeechBaseline.reset()
}

$effect(() => {
  if (!effective || web.verifying.has(project.id)) return
  if (rebase) {
    if (rebase.id === effective.project_id) applyUpdated(rebase.card, effective)
    rebase = undefined
  }
  const switchedProject = effective.project_id !== syncedProjectId
  if (switchedProject) {
    syncedProjectId = effective.project_id
    syncWebSearch(effective)
    syncWebFetch(effective)
    syncMediaUnderstandingImage(effective)
    syncMediaUnderstandingAudio(effective)
    syncMediaGenerationImage(effective)
    syncMediaGenerationSpeech(effective)
    return
  }
  const wsKey = `${effective.project_id}:${JSON.stringify(effective.web_search)}`
  if (wsKey !== syncedWsKey && !wsBaseline.dirty) syncWebSearch(effective)
  const fetchKey = `${effective.project_id}:${JSON.stringify(effective.web_fetch)}`
  if (fetchKey !== syncedFetchKey && !fetchBaseline.dirty) syncWebFetch(effective)
  const muImgKey = `${effective.project_id}:${JSON.stringify(effective.media_understanding.image)}`
  if (muImgKey !== syncedMuImgKey && !muImgBaseline.dirty) syncMediaUnderstandingImage(effective)
  const muAudKey = `${effective.project_id}:${JSON.stringify(effective.media_understanding.audio)}`
  if (muAudKey !== syncedMuAudKey && !muAudBaseline.dirty) syncMediaUnderstandingAudio(effective)
  const mgImgKey = `${effective.project_id}:${JSON.stringify(effective.media_generation.image)}`
  if (mgImgKey !== syncedMgImgKey && !mgImgBaseline.dirty) syncMediaGenerationImage(effective)
  const mgSpeechKey = `${effective.project_id}:${JSON.stringify(effective.media_generation.speech)}`
  if (mgSpeechKey !== syncedMgSpeechKey && !mgSpeechBaseline.dirty) syncMediaGenerationSpeech(effective)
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

const stale = $derived(snapshotStale(queryClient, ['project-effective-config', project.id], effectiveQuery))

// 成功响应本身就是完整快照；写后失败时仅回读，不重放覆写。
async function commit(
  write: () => Promise<EffectiveProjectConfigView>,
  sync: (next: EffectiveProjectConfigView) => void,
  success: string,
): Promise<void> {
  if (stale || !effective || webBusy) return
  const id = project.id
  let committed = false
  try {
    const updated = await web.save(id, write)
    if (project.id === id) sync(updated)
  } catch (error) {
    if (!isCommitted(error)) throw error
    committed = true
    // 清除已提交卡片的草稿；回读完成前不允许从旧快照再次写入。
    if (project.id === id && effective) sync(effective)
  }
  const result = await refreshSnapshots(queryClient, [['project', id]])
  if (result === 'stale' || web.verifying.has(id)) toast.warning(m.operation_refresh_failed())
  else if (committed) toast.warning(m.operation_committed())
  else toast.success(success)
}

function applyUpdated(card: CapabilityCard, next: EffectiveProjectConfigView): void {
  if (card === 'web_search') syncWebSearch(next)
  else if (card === 'web_fetch') syncWebFetch(next)
  else if (card === 'mu_image') syncMediaUnderstandingImage(next)
  else if (card === 'mu_audio') syncMediaUnderstandingAudio(next)
  else if (card === 'mg_image') syncMediaGenerationImage(next)
  else if (card === 'mg_speech') syncMediaGenerationSpeech(next)
}

async function saveWeb(card: 'web_fetch' | 'web_search', write: () => Promise<EffectiveProjectConfigView>) {
  if (stale || !effective || webBusy) return
  const id = project.id
  try {
    const updated = await web.save(id, write, () => {
      if (project.id === id) rebase = { id, card }
    })
    if (project.id === id) applyUpdated(card, updated)
    await refreshSnapshots(queryClient, [['project', id]])
    if (project.id === id) toast.success(m.projects_features_saved())
  } catch {
    // 失败由按项目隔离的 web.failure 显示；普通校验错误不丢弃草稿。
    return
  }
}
function saveWebFetch() {
  const id = project.id
  const payload =
    fetchMode === 'inherit'
      ? ({ mode: 'inherit' } as const)
      : ({ mode: 'override', config: { enabled: fetchEnabled } } as const)
  return saveWeb('web_fetch', () => admin.projects.features.updateWebFetch(id, payload))
}
function saveWebSearch() {
  const id = project.id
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
  return saveWeb('web_search', () => admin.projects.features.updateWebSearch(id, payload))
}

// 不同卡可先后提交；回读期间保留其他卡的草稿，不能以旧快照继续写入。
let mediaQueue: Promise<void> = Promise.resolve()
function saveMedia(card: CapabilityCard, write: () => Promise<EffectiveProjectConfigView>) {
  const id = project.id
  const next = mediaQueue.then(async () => {
    if (project.id !== id) return
    if (stale || !effective || web.locked(id)) {
      errors[card] = m.operation_snapshot_stale()
      return
    }
    const updated = await web.save(id, write, () => {
      if (project.id === id) rebase = { id, card }
    })
    if (project.id !== id) return
    applyUpdated(card, updated)
    const result = await refreshSnapshots(queryClient, [['project', id]])
    if (result === 'stale') toast.warning(m.operation_refresh_failed())
    else toast.success(m.projects_features_saved())
  })
  mediaQueue = next.then(
    () => undefined,
    () => undefined,
  )
  return next
}
async function saveMediaUnderstandingImage(): Promise<void> {
  if (muImgSaving) return
  errors.mu_image = ''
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
    const id = project.id
    await saveMedia('mu_image', () => admin.projects.features.updateMediaUnderstandingImage(id, payload))
  } catch (error) {
    errors.mu_image = localizeBackendErrorMessage(error)
  } finally {
    muImgSaving = false
  }
}

async function saveMediaUnderstandingAudio(): Promise<void> {
  if (muAudSaving) return
  errors.mu_audio = ''
  muAudSaving = true
  try {
    if (muAudMode === 'override')
      requireVisibleAudio(muAudDefaultPrompt, muAudDefaultLanguage, muAudModelId, muAudSttRouteId)
    const maxDurationText = String(muAudMaxDuration ?? '').trim()
    const parsedMaxDuration = maxDurationText ? Number(maxDurationText) : null
    if (
      muAudMode === 'override' &&
      parsedMaxDuration !== null &&
      (!Number.isInteger(parsedMaxDuration) || parsedMaxDuration <= 0)
    ) {
      errors.mu_audio = m.projects_features_invalid_duration()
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
    const id = project.id
    await saveMedia('mu_audio', () => admin.projects.features.updateMediaUnderstandingAudio(id, payload))
  } catch (error) {
    errors.mu_audio = localizeBackendErrorMessage(error)
  } finally {
    muAudSaving = false
  }
}

async function saveMediaGenerationImage(): Promise<void> {
  if (mgImgSaving) return
  errors.mg_image = ''
  mgImgSaving = true
  try {
    const payload =
      mgImgMode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({ mode: 'override', config: { enabled: mgImgEnabled } } as const)
    const id = project.id
    await saveMedia('mg_image', () => admin.projects.features.updateMediaGenerationImage(id, payload))
  } catch (error) {
    errors.mg_image = localizeBackendErrorMessage(error)
  } finally {
    mgImgSaving = false
  }
}

async function saveMediaGenerationSpeech(): Promise<void> {
  if (mgSpeechSaving) return
  errors.mg_speech = ''
  mgSpeechSaving = true
  try {
    const payload =
      mgSpeechMode === 'inherit'
        ? ({ mode: 'inherit' } as const)
        : ({ mode: 'override', config: { enabled: mgSpeechEnabled } } as const)
    const id = project.id
    await saveMedia('mg_speech', () => admin.projects.features.updateMediaGenerationSpeech(id, payload))
  } catch (error) {
    errors.mg_speech = localizeBackendErrorMessage(error)
  } finally {
    mgSpeechSaving = false
  }
}
</script>

<DraftDiscardDialog {guard} />

{#if effectiveQuery.isError}
  <RequestFailure
    title={m.projects_features_load_failed()}
    message={[web.failure(project.id), effectiveQuery.error]
      .filter(Boolean)
      .map((error) => localizeBackendErrorMessage(error))
      .join(' ')}
    retry={() => effectiveQuery.refetch()}
    retrying={effectiveQuery.isFetching} />
{:else if stale || web.verifying.has(project.id)}
  <p role="alert">
    {m.operation_snapshot_stale()}
    {web.failure(project.id) ? localizeBackendErrorMessage(web.failure(project.id)) : ''}
  </p>
{:else if effectiveQuery.isPending || !effective}
  <div class="flex flex-col gap-4">
    <Skeleton class="h-14 w-full" />
    <Skeleton class="h-14 w-full" />
  </div>
{:else}
  <div class="@container/feature grid min-w-0 gap-8">
    {#if feature === 'web-search'}
      {#if web.failure(project.id) && !webBusy}
        <Alert.Root variant="destructive">
          <Alert.Description>{localizeBackendErrorMessage(web.failure(project.id))}</Alert.Description>
        </Alert.Root>
      {/if}
      <ProjectFeatureSection
        title={m.web_search_title()}
        view={effective.web_search}
        bind:mode={wsMode}
        bind:enabled={wsEnabled}
        dirty={wsBaseline.dirty}
        saving={webSaving}
        save={saveWebSearch}
        cancel={() => guard.request(() => syncWebSearch(effective))}>
        {#if wsMode === 'override'}
          <div class="mt-4 grid gap-3">
            <Field.Field class="min-w-0">
              <Field.Label for="proj-ws-route">{m.web_search_external_route()}</Field.Label>
              <SearchCombobox
                id="proj-ws-route"
                value={wsRouteId}
                options={externalSearchRoutes.map((route) => ({
                  ...logicalModelOption({
                    id: route.model_id,
                    model_id: route.model_id,
                    display_name: route.display_name,
                  }),
                  disabled: !route.available,
                }))}
                ariaLabel={m.web_search_external_route()}
                placeholder={m.projects_features_select_route()}
                emptyText={m.common_no_matching_models()}
                clearLabel={m.common_clear()}
                disabled={webSaving || !externalSearchRoutesQuery.isSuccess}
                onValueChange={(next: string) => (wsRouteId = next)} />
            </Field.Field>
            {#if externalSearchRoutesQuery.isError}
              <RequestFailure
                title={m.web_search_external_routes_not_loaded()}
                message={localizeBackendErrorMessage(externalSearchRoutesQuery.error)}
                retry={() => externalSearchRoutesQuery.refetch()}
                retrying={externalSearchRoutesQuery.isFetching} />
            {:else if externalSearchRoutesQuery.isSuccess && !externalSearchRoutes.length}
              <p class="text-sm text-muted-foreground">{m.web_search_no_eligible_routes()}</p>
            {/if}
          </div>
        {/if}
      </ProjectFeatureSection>
      {#if cliEnabled || fetchBaseline.dirty}
        <ProjectFeatureSection
          title={m.projects_features_cli_fetch()}
          showTitle
          inheritLabel={m.projects_features_follow_search()}
          view={{ effective: effective.web_fetch.effective, global_enabled: effective.web_search.effective.enabled }}
          bind:mode={fetchMode}
          bind:enabled={fetchEnabled}
          dirty={fetchBaseline.dirty}
          saving={webSaving}
          save={saveWebFetch}
          cancel={() => guard.request(() => syncWebFetch(effective))}>
          <p class="mt-3 text-sm text-muted-foreground">{m.projects_features_cli_fetch_hint()}</p>
        </ProjectFeatureSection>
      {/if}
      <ExtensionSlot slot="project-web-search:fetch-extensions" {capabilities} props={{ project, capabilities }} />
    {:else if feature === 'media-understanding'}
      <ProjectFeatureSection
        title={m.projects_features_media_image_title()}
        showTitle
        view={effective.media_understanding.image}
        available={effective.media_understanding.image.effective.state === 'available'}
        bind:mode={muImgMode}
        bind:enabled={muImgEnabled}
        dirty={muImgBaseline.dirty}
        saving={muImgSaving}
        error={errors.mu_image}
        save={saveMediaUnderstandingImage}
        cancel={() => guard.request(() => syncMediaUnderstandingImage(effective))}>
        {#if muImgMode === 'override'}
          <div class="mt-4 grid gap-4 @lg/feature:grid-cols-2">
            <Field.Field class="min-w-0">
              <Field.Label for="proj-mu-img-model">{m.projects_features_model_route()}</Field.Label>
              <SearchCombobox
                id="proj-mu-img-model"
                value={muImgModelId}
                options={imageUnderstandingModels.map(logicalModelOption)}
                ariaLabel={m.projects_features_model_route()}
                placeholder={m.projects_features_select_route()}
                emptyText={m.common_no_matching_models()}
                clearLabel={m.common_clear()}
                disabled={muImgSaving}
                onValueChange={(next: string) => (muImgModelId = next)} />
            </Field.Field>
            <Field.Field>
              <Field.Label for="proj-mu-img-thinking">{m.projects_features_thinking_level()}</Field.Label>
              <Select.Root type="single" bind:value={muImgThinking}>
                <Select.Trigger id="proj-mu-img-thinking" class="w-full">
                  {muImgThinking || m.projects_features_select_thinking()}
                </Select.Trigger>
                <Select.Content>
                  <Select.Item value="" label={m.projects_features_select_thinking()} />
                  {#each imageThinkingLevels as level (level)}<Select.Item value={level} label={level} />{/each}
                </Select.Content>
              </Select.Root>
            </Field.Field>
          </div>
        {/if}
      </ProjectFeatureSection>
      <ProjectFeatureSection
        title={m.projects_features_media_audio_title()}
        showTitle
        view={effective.media_understanding.audio}
        available={effective.media_understanding.audio.effective.state === 'available'}
        bind:mode={muAudMode}
        bind:enabled={muAudEnabled}
        dirty={muAudBaseline.dirty}
        saving={muAudSaving}
        error={errors.mu_audio}
        save={saveMediaUnderstandingAudio}
        cancel={() => guard.request(() => syncMediaUnderstandingAudio(effective))}>
        {#if muAudMode === 'override'}
          <div class="mt-4 grid gap-4">
            <Field.Field>
              <Field.Label for="proj-mu-aud-exec-mode">{m.projects_features_audio_mode()}</Field.Label>
              <Select.Root type="single" bind:value={muAudExecMode}>
                <Select.Trigger id="proj-mu-aud-exec-mode" class="w-full">
                  {muAudExecMode === 'stt_bridge'
                    ? m.projects_features_audio_mode_stt_bridge()
                    : m.projects_features_audio_mode_native()}
                </Select.Trigger>
                <Select.Content>
                  <Select.Item value="native_inference" label={m.projects_features_audio_mode_native()} /><Select.Item
                    value="stt_bridge"
                    label={m.projects_features_audio_mode_stt_bridge()} />
                </Select.Content>
              </Select.Root>
            </Field.Field>

            <div class="grid gap-4 @lg/feature:grid-cols-2">
              <Field.Field class="min-w-0">
                <Field.Label for="proj-mu-aud-model">{m.projects_features_model_route()}</Field.Label>
                <SearchCombobox
                  id="proj-mu-aud-model"
                  value={muAudModelId}
                  options={audioUnderstandingModels.map(logicalModelOption)}
                  ariaLabel={m.projects_features_model_route()}
                  placeholder={m.projects_features_select_route()}
                  emptyText={m.common_no_matching_models()}
                  clearLabel={m.common_clear()}
                  disabled={muAudSaving}
                  onValueChange={(next: string) => (muAudModelId = next)} />
              </Field.Field>
              <Field.Field>
                <Field.Label for="proj-mu-aud-thinking">{m.projects_features_thinking_level()}</Field.Label>
                <Select.Root type="single" bind:value={muAudThinking}>
                  <Select.Trigger id="proj-mu-aud-thinking" class="w-full">
                    {muAudThinking || m.projects_features_select_thinking()}
                  </Select.Trigger>
                  <Select.Content>
                    <Select.Item value="" label={m.projects_features_select_thinking()} />
                    {#each audioThinkingLevels as level (level)}<Select.Item value={level} label={level} />{/each}
                  </Select.Content>
                </Select.Root>
              </Field.Field>
            </div>

            {#if muAudExecMode === 'stt_bridge'}
              <div class="grid gap-4 @lg/feature:grid-cols-2">
                <Field.Field class="min-w-0">
                  <Field.Label for="proj-mu-aud-stt-route">{m.projects_features_stt_route()}</Field.Label>
                  <SearchCombobox
                    id="proj-mu-aud-stt-route"
                    value={muAudSttRouteId}
                    options={eligibleSttRoutes.map(logicalModelOption)}
                    ariaLabel={m.projects_features_stt_route()}
                    placeholder={m.projects_features_select_route()}
                    emptyText={m.common_no_matching_models()}
                    clearLabel={m.common_clear()}
                    disabled={muAudSaving}
                    onValueChange={(next: string) => (muAudSttRouteId = next)} />
                </Field.Field>
                <Field.Field>
                  <Field.Label for="proj-mu-aud-max-duration">
                    {m.projects_features_max_audio_duration()}
                  </Field.Label>
                  <Input id="proj-mu-aud-max-duration" type="number" min="1" bind:value={muAudMaxDuration} />
                </Field.Field>
              </div>
              <div class="grid gap-4 @lg/feature:grid-cols-2">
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
      </ProjectFeatureSection>
    {:else if feature === 'media-generation'}
      <ProjectFeatureSection
        title={m.projects_features_gen_image_title()}
        showTitle
        view={effective.media_generation.image}
        available={eligibleImageGenRoutesQuery.isSuccess &&
          eligibleImageGenRoutes.length > 0 &&
          effective.media_generation.image.validation.valid}
        bind:mode={mgImgMode}
        bind:enabled={mgImgEnabled}
        dirty={mgImgBaseline.dirty}
        saving={mgImgSaving}
        error={errors.mg_image}
        save={saveMediaGenerationImage}
        cancel={() => guard.request(() => syncMediaGenerationImage(effective))}>
        <div class="mt-4 grid gap-3">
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
        </div>
      </ProjectFeatureSection>
      <ProjectFeatureSection
        title={m.projects_features_gen_speech_title()}
        showTitle
        view={effective.media_generation.speech}
        available={eligibleSpeechGenRoutesQuery.isSuccess &&
          eligibleSpeechGenRoutes.length > 0 &&
          effective.media_generation.speech.validation.valid}
        bind:mode={mgSpeechMode}
        bind:enabled={mgSpeechEnabled}
        dirty={mgSpeechBaseline.dirty}
        saving={mgSpeechSaving}
        error={errors.mg_speech}
        save={saveMediaGenerationSpeech}
        cancel={() => guard.request(() => syncMediaGenerationSpeech(effective))}>
        <div class="mt-4 grid gap-3">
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
        </div>
      </ProjectFeatureSection>
    {:else if feature === 'reversible-redaction'}
      <ProjectRedactionSection {commit} projectId={project.id} effective={effective.reversible_redaction} />
    {:else}
      <ProjectFeatureCenter {effective} />
    {/if}
  </div>
{/if}
