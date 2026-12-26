import { sortLogicalModels } from '#lib/logical-model.js'
import type {
  AudioUnderstandingMode,
  EligibleMediaModel,
  EligibleSttRoute,
  MediaUnderstandingKindConfig,
  MediaUnderstandingState,
  ThinkingLevel,
  UpdateMediaUnderstandingConfig,
} from '#lib/types.js'

const MAX_U32 = 4_294_967_295

export interface NormalizedAudioConfig {
  enabled: boolean
  state: MediaUnderstandingState
  mode: AudioUnderstandingMode
  modelId: string
  thinkingLevel: ThinkingLevel | ''
  sttRouteId: string
  defaultLanguage: string
  defaultPrompt: string
  maxAudioDurationSec: number | null
  eligibleModels: EligibleMediaModel[]
  eligibleSttRoutes: EligibleSttRoute[]
  eligibleTextModels: EligibleMediaModel[]
}

export interface AudioUnderstandingDraft {
  mode: AudioUnderstandingMode
  nativeModelId: string
  nativeThinkingLevel: ThinkingLevel | ''
  sttRouteId: string
  analysisModelId: string
  analysisThinkingLevel: ThinkingLevel | ''
  defaultLanguage: string
  defaultPrompt: string
  maxAudioDurationSecText: string
}

export type DurationParseResult = { valid: true; value: number | null } | { valid: false; value: null }

export interface AudioDraftValidation {
  hasChanges: boolean
  valid: boolean
  canSave: boolean
  durationInvalid: boolean
  sttRouteMissing: boolean
  sttRouteUnavailable: boolean
  modelMissing: boolean
  modelUnavailable: boolean
  thinkingLevelMissing: boolean
  thinkingLevelUnavailable: boolean
}

export function supportedThinkingLevel(
  model: EligibleMediaModel | undefined,
  preferred?: ThinkingLevel | null,
): ThinkingLevel | '' {
  if (!model) return ''
  if (preferred && model.supported_thinking_levels.includes(preferred)) return preferred
  if (model.supported_thinking_levels.includes('medium')) return 'medium'
  return model.supported_thinking_levels[0] ?? ''
}

export function normalizeOptionalText(value: string | null | undefined): string | null {
  const trimmed = value?.trim() ?? ''
  return trimmed.length > 0 ? trimmed : null
}

export function parseMaxAudioDurationSec(raw: string | number | null | undefined): DurationParseResult {
  const trimmed = raw == null ? '' : String(raw).trim()
  if (!trimmed) return { valid: true, value: null }
  if (!/^\d+$/.test(trimmed)) return { valid: false, value: null }
  const parsed = Number(trimmed)
  if (!Number.isSafeInteger(parsed) || parsed < 1 || parsed > MAX_U32) return { valid: false, value: null }
  return { valid: true, value: parsed }
}

export function normalizeAudioConfig(config: MediaUnderstandingKindConfig): NormalizedAudioConfig {
  const mode: AudioUnderstandingMode = config.mode === 'stt_bridge' ? 'stt_bridge' : 'native_inference'
  return {
    enabled: config.enabled,
    state: config.state,
    mode,
    modelId: config.model_id ?? '',
    thinkingLevel: config.thinking_level ?? '',
    sttRouteId: config.stt_route_id ?? '',
    defaultLanguage: config.default_language ?? '',
    defaultPrompt: config.default_prompt ?? '',
    maxAudioDurationSec: config.max_audio_duration_sec ?? null,
    eligibleModels: sortLogicalModels(config.eligible_models ?? []),
    eligibleSttRoutes: sortLogicalModels(config.eligible_stt_routes ?? []),
    eligibleTextModels: sortLogicalModels(config.eligible_text_models ?? []),
  }
}

export function createAudioDraft(config: MediaUnderstandingKindConfig): AudioUnderstandingDraft {
  const saved = normalizeAudioConfig(config)
  const isStt = saved.mode === 'stt_bridge'
  return {
    mode: saved.mode,
    nativeModelId: isStt ? '' : saved.modelId,
    nativeThinkingLevel: isStt ? '' : saved.thinkingLevel,
    sttRouteId: saved.sttRouteId,
    analysisModelId: isStt ? saved.modelId : '',
    analysisThinkingLevel: isStt ? saved.thinkingLevel : '',
    defaultLanguage: saved.defaultLanguage,
    defaultPrompt: saved.defaultPrompt,
    maxAudioDurationSecText: saved.maxAudioDurationSec != null ? String(saved.maxAudioDurationSec) : '',
  }
}

export function savedAudioBindingSignature(saved: NormalizedAudioConfig): string {
  return JSON.stringify([
    saved.mode,
    saved.modelId,
    saved.thinkingLevel,
    saved.sttRouteId,
    normalizeOptionalText(saved.defaultLanguage),
    normalizeOptionalText(saved.defaultPrompt),
    saved.maxAudioDurationSec,
  ])
}

// 启停回执只能推进同一绑定上的草稿；并发刷新或其他绑定仍需原版本做冲突检测。
export function audioRevisionAfterToggle(
  revision: number,
  base: number,
  binding: string,
  receipt: MediaUnderstandingKindConfig & { revision: number },
) {
  return revision === base && savedAudioBindingSignature(normalizeAudioConfig(receipt)) === binding
    ? receipt.revision
    : revision
}

export function countConfiguredAdvancedSttParams(draft: AudioUnderstandingDraft): number {
  let count = 0
  if (normalizeOptionalText(draft.defaultLanguage) !== null) count += 1
  if (normalizeOptionalText(draft.defaultPrompt) !== null) count += 1
  if (String(draft.maxAudioDurationSecText ?? '').trim().length > 0) count += 1
  return count
}

export function isAudioSavedBindingReady(saved: NormalizedAudioConfig): boolean {
  if (saved.mode === 'stt_bridge') {
    const sttOk = Boolean(saved.sttRouteId && saved.eligibleSttRoutes.some((route) => route.id === saved.sttRouteId))
    const model = saved.eligibleTextModels.find((candidate) => candidate.id === saved.modelId)
    const modelOk = Boolean(
      model && saved.thinkingLevel && model.supported_thinking_levels.includes(saved.thinkingLevel),
    )
    return sttOk && modelOk
  }

  const model = saved.eligibleModels.find((candidate) => candidate.id === saved.modelId)
  return Boolean(model && saved.thinkingLevel && model.supported_thinking_levels.includes(saved.thinkingLevel))
}

export function hasAudioDraftChanges(saved: NormalizedAudioConfig, draft: AudioUnderstandingDraft): boolean {
  if (draft.mode !== saved.mode) return true

  if (draft.mode === 'native_inference') {
    return draft.nativeModelId !== saved.modelId || draft.nativeThinkingLevel !== saved.thinkingLevel
  }

  const duration = parseMaxAudioDurationSec(draft.maxAudioDurationSecText)
  const durationChanged = !duration.valid || duration.value !== saved.maxAudioDurationSec
  return (
    draft.sttRouteId !== saved.sttRouteId ||
    draft.analysisModelId !== saved.modelId ||
    draft.analysisThinkingLevel !== saved.thinkingLevel ||
    normalizeOptionalText(draft.defaultLanguage) !== normalizeOptionalText(saved.defaultLanguage) ||
    normalizeOptionalText(draft.defaultPrompt) !== normalizeOptionalText(saved.defaultPrompt) ||
    durationChanged
  )
}

export function validateAudioDraft(saved: NormalizedAudioConfig, draft: AudioUnderstandingDraft): AudioDraftValidation {
  const hasChanges = hasAudioDraftChanges(saved, draft)

  if (draft.mode === 'native_inference') {
    const selectedModel = saved.eligibleModels.find((candidate) => candidate.id === draft.nativeModelId)
    const modelMissing = !draft.nativeModelId
    const modelUnavailable = Boolean(draft.nativeModelId && !selectedModel)
    const supportsThinking = Boolean(selectedModel && selectedModel.supported_thinking_levels.length > 0)
    const thinkingLevelMissing = Boolean(selectedModel && supportsThinking && !draft.nativeThinkingLevel)
    const thinkingLevelUnavailable = Boolean(
      selectedModel &&
      draft.nativeThinkingLevel &&
      !selectedModel.supported_thinking_levels.includes(draft.nativeThinkingLevel),
    )
    const valid = Boolean(
      selectedModel &&
      supportsThinking &&
      draft.nativeThinkingLevel &&
      selectedModel.supported_thinking_levels.includes(draft.nativeThinkingLevel),
    )
    return {
      hasChanges,
      valid,
      canSave: hasChanges && (!saved.enabled || valid),
      durationInvalid: false,
      sttRouteMissing: false,
      sttRouteUnavailable: false,
      modelMissing,
      modelUnavailable,
      thinkingLevelMissing,
      thinkingLevelUnavailable,
    }
  }

  const duration = parseMaxAudioDurationSec(draft.maxAudioDurationSecText)
  const durationInvalid = !duration.valid
  const selectedStt = saved.eligibleSttRoutes.find((route) => route.id === draft.sttRouteId)
  const sttRouteMissing = !draft.sttRouteId
  const sttRouteUnavailable = Boolean(draft.sttRouteId && !selectedStt)
  const selectedModel = saved.eligibleTextModels.find((candidate) => candidate.id === draft.analysisModelId)
  const modelMissing = !draft.analysisModelId
  const modelUnavailable = Boolean(draft.analysisModelId && !selectedModel)
  const supportsThinking = Boolean(selectedModel && selectedModel.supported_thinking_levels.length > 0)
  const thinkingLevelMissing = Boolean(selectedModel && supportsThinking && !draft.analysisThinkingLevel)
  const thinkingLevelUnavailable = Boolean(
    selectedModel &&
    draft.analysisThinkingLevel &&
    !selectedModel.supported_thinking_levels.includes(draft.analysisThinkingLevel),
  )
  const valid = Boolean(
    !durationInvalid &&
    selectedStt &&
    selectedModel &&
    supportsThinking &&
    draft.analysisThinkingLevel &&
    selectedModel.supported_thinking_levels.includes(draft.analysisThinkingLevel),
  )
  return {
    hasChanges,
    valid,
    canSave: hasChanges && !durationInvalid && (!saved.enabled || valid),
    durationInvalid,
    sttRouteMissing,
    sttRouteUnavailable,
    modelMissing,
    modelUnavailable,
    thinkingLevelMissing,
    thinkingLevelUnavailable,
  }
}

export function requireVisibleAudio(...values: string[]) {
  if (values.some((value) => value.trim() === '[redacted]')) throw new Error('Hidden audio setting')
}
export function buildAudioTogglePayload(
  saved: NormalizedAudioConfig,
  enabled: boolean,
): UpdateMediaUnderstandingConfig {
  requireVisibleAudio(saved.defaultPrompt, saved.defaultLanguage, saved.modelId, saved.sttRouteId)
  if (saved.mode === 'stt_bridge') {
    return {
      enabled,
      mode: 'stt_bridge',
      model_id: saved.modelId || null,
      thinking_level: saved.thinkingLevel || null,
      stt_route_id: saved.sttRouteId || null,
      default_language: normalizeOptionalText(saved.defaultLanguage),
      default_prompt: normalizeOptionalText(saved.defaultPrompt),
      max_audio_duration_sec: saved.maxAudioDurationSec,
    }
  }

  return {
    enabled,
    mode: 'native_inference',
    model_id: saved.modelId || null,
    thinking_level: saved.thinkingLevel || null,
    stt_route_id: null,
    default_language: null,
    default_prompt: null,
    max_audio_duration_sec: null,
  }
}

export function buildAudioSavePayload(
  saved: NormalizedAudioConfig,
  draft: AudioUnderstandingDraft,
): UpdateMediaUnderstandingConfig {
  requireVisibleAudio(
    draft.defaultPrompt,
    draft.defaultLanguage,
    draft.nativeModelId,
    draft.analysisModelId,
    draft.sttRouteId,
  )
  if (draft.mode === 'stt_bridge') {
    const duration = parseMaxAudioDurationSec(draft.maxAudioDurationSecText)
    return {
      enabled: saved.enabled,
      mode: 'stt_bridge',
      model_id: draft.analysisModelId || null,
      thinking_level: draft.analysisThinkingLevel || null,
      stt_route_id: draft.sttRouteId || null,
      default_language: normalizeOptionalText(draft.defaultLanguage),
      default_prompt: normalizeOptionalText(draft.defaultPrompt),
      max_audio_duration_sec: duration.valid ? duration.value : null,
    }
  }

  return {
    enabled: saved.enabled,
    mode: 'native_inference',
    model_id: draft.nativeModelId || null,
    thinking_level: draft.nativeThinkingLevel || null,
    stt_route_id: null,
    default_language: null,
    default_prompt: null,
    max_audio_duration_sec: null,
  }
}

export function audioStateTone(state: MediaUnderstandingState): 'healthy' | 'warning' | 'neutral' {
  switch (state) {
    case 'available':
      return 'healthy'
    case 'unavailable':
      return 'warning'
    default:
      return 'neutral'
  }
}
