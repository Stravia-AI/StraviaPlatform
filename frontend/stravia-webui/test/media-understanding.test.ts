import { describe, expect, test } from 'bun:test'

import { localizeBackendErrorMessage } from '../src/lib/backend-error'
import { logicalModelOption } from '../src/lib/logical-model'
import { understanding } from '../src/lib/media-snapshot'
import {
  audioRevisionAfterToggle,
  savedAudioBindingSignature,
  audioStateTone,
  buildAudioSavePayload,
  buildAudioTogglePayload,
  countConfiguredAdvancedSttParams,
  createAudioDraft,
  hasAudioDraftChanges,
  isAudioSavedBindingReady,
  normalizeAudioConfig,
  parseMaxAudioDurationSec,
  supportedThinkingLevel,
  validateAudioDraft,
} from '../src/lib/media-understanding'
import type { EligibleMediaModel, EligibleSttRoute, MediaUnderstandingKindConfig } from '../src/lib/types'

test('redacted audio values cannot be toggled or saved, ordinary token text round-trips', () => {
  const raw = makeAudioConfig({ mode: 'stt_bridge', default_prompt: '[redacted]' })
  const saved = normalizeAudioConfig(raw)
  const draft = createAudioDraft(raw)
  expect(() => buildAudioTogglePayload(saved, true)).toThrow()
  expect(() => buildAudioSavePayload(saved, draft)).toThrow()
  draft.defaultPrompt = 'explain the token count'
  expect(buildAudioSavePayload(saved, draft).default_prompt).toBe(draft.defaultPrompt)
})
test('toggle advances only a draft based on the same revision and unchanged binding', () => {
  const audio = makeAudioConfig({ mode: 'stt_bridge', model_id: 'model-a', default_prompt: 'original' })
  const signature = savedAudioBindingSignature(normalizeAudioConfig(audio))
  const receipt = { ...audio, enabled: true, revision: 7 }
  expect(audioRevisionAfterToggle(1, 1, signature, receipt)).toBe(7)
  expect(audioRevisionAfterToggle(1, 2, signature, receipt)).toBe(1)
  expect(audioRevisionAfterToggle(1, 1, signature, { ...receipt, revision: 9, model_id: 'model-b' })).toBe(1)
  expect(audioRevisionAfterToggle(1, 1, signature, { ...receipt, revision: 9, default_prompt: 'new' })).toBe(1)
})
const nativeAudioModel: EligibleMediaModel = {
  id: 'route-native-audio',
  model_id: 'gemini-audio-pro',
  display_name: 'Gemini Audio Pro',
  supported_thinking_levels: ['low', 'medium', 'high'],
}

const textAnalysisModel: EligibleMediaModel = {
  id: 'route-text-analysis',
  model_id: 'gpt-5-mini',
  display_name: 'GPT-5 Mini',
  supported_thinking_levels: ['medium', 'high'],
}

const sttRouteWhisper: EligibleSttRoute = {
  id: 'route-stt-whisper',
  model_id: 'whisper-large-v3',
  display_name: 'Whisper Large v3',
}

function makeAudioConfig(overrides: Partial<MediaUnderstandingKindConfig> = {}): MediaUnderstandingKindConfig {
  return {
    enabled: false,
    model_id: null,
    thinking_level: null,
    state: 'disabled',
    eligible_models: [nativeAudioModel],
    mode: 'native_inference',
    stt_route_id: null,
    default_language: null,
    default_prompt: null,
    max_audio_duration_sec: null,
    eligible_stt_routes: [sttRouteWhisper],
    eligible_text_models: [textAnalysisModel],
    ...overrides,
  }
}

test('media snapshots preserve distinct token model IDs and editable STT prompts', () => {
  const prompt = 'Use basic punctuation and highlight key details. See https://docs.example.test/terms'
  const audio = makeAudioConfig({
    mode: 'stt_bridge',
    model_id: 'org/token',
    default_prompt: prompt,
    eligible_text_models: [
      { ...textAnalysisModel, model_id: 'org/token' },
      { ...textAnalysisModel, id: 'second', model_id: 'team.token' },
    ],
  })
  const snapshot = understanding({ image: { ...makeAudioConfig(), revision: 1 }, audio: { ...audio, revision: 1 } })
  const saved = normalizeAudioConfig(snapshot.audio)
  expect(buildAudioTogglePayload(saved, true).default_prompt).toBe(prompt)
  expect(buildAudioSavePayload(saved, createAudioDraft(snapshot.audio)).model_id).toBe('org/token')
})

describe('media understanding audio helpers', () => {
  test('defaults missing optional audio fields cleanly for legacy payloads', () => {
    const legacy: MediaUnderstandingKindConfig = {
      enabled: false,
      model_id: null,
      thinking_level: null,
      state: 'disabled',
      eligible_models: [],
    }
    const normalized = normalizeAudioConfig(legacy)
    expect(normalized.mode).toBe('native_inference')
    expect(normalized.eligibleSttRoutes).toEqual([])
    expect(normalized.eligibleTextModels).toEqual([])
    expect(normalized.sttRouteId).toBe('')
    expect(normalized.defaultLanguage).toBe('')
    expect(normalized.defaultPrompt).toBe('')
    expect(normalized.maxAudioDurationSec).toBeNull()
  })

  test('switches between native_inference and stt_bridge while preserving draft selections', () => {
    const config = makeAudioConfig({
      enabled: true,
      state: 'available',
      mode: 'native_inference',
      model_id: nativeAudioModel.id,
      thinking_level: 'high',
    })
    const saved = normalizeAudioConfig(config)
    const draft = createAudioDraft(config)

    expect(hasAudioDraftChanges(saved, draft)).toBe(false)
    expect(isAudioSavedBindingReady(saved)).toBe(true)

    // Switching mode marks draft dirty and prevents saving while enabled until STT + analysis model are chosen.
    draft.mode = 'stt_bridge'
    let validation = validateAudioDraft(saved, draft)
    expect(validation.hasChanges).toBe(true)
    expect(validation.sttRouteMissing).toBe(true)
    expect(validation.modelMissing).toBe(true)
    expect(validation.valid).toBe(false)
    expect(validation.canSave).toBe(false)

    // Filling STT route + analysis model + thinking level makes stt_bridge saveable.
    draft.sttRouteId = sttRouteWhisper.id
    draft.analysisModelId = textAnalysisModel.id
    draft.analysisThinkingLevel = supportedThinkingLevel(textAnalysisModel, null)
    expect(draft.analysisThinkingLevel).toBe('medium')

    validation = validateAudioDraft(saved, draft)
    expect(validation.valid).toBe(true)
    expect(validation.canSave).toBe(true)

    // Switching back to native_inference restores saved native selection and clears dirty flag.
    draft.mode = 'native_inference'
    expect(draft.nativeModelId).toBe(nativeAudioModel.id)
    expect(draft.nativeThinkingLevel).toBe('high')
    expect(hasAudioDraftChanges(saved, draft)).toBe(false)
  })

  test('builds complete stt_bridge payload including normalized optional STT parameters', () => {
    const config = makeAudioConfig({ enabled: false, mode: 'native_inference' })
    const saved = normalizeAudioConfig(config)
    const draft = createAudioDraft(config)

    draft.mode = 'stt_bridge'
    draft.sttRouteId = sttRouteWhisper.id
    draft.analysisModelId = textAnalysisModel.id
    draft.analysisThinkingLevel = 'high'
    draft.defaultLanguage = '  zh  '
    draft.defaultPrompt = '  Kubernetes, Stravia  '
    draft.maxAudioDurationSecText = '600'

    expect(countConfiguredAdvancedSttParams(draft)).toBe(3)
    expect(validateAudioDraft(saved, draft).canSave).toBe(true)
    expect(buildAudioSavePayload(saved, draft)).toEqual({
      enabled: false,
      mode: 'stt_bridge',
      model_id: textAnalysisModel.id,
      thinking_level: 'high',
      stt_route_id: sttRouteWhisper.id,
      default_language: 'zh',
      default_prompt: 'Kubernetes, Stravia',
      max_audio_duration_sec: 600,
    })
  })

  test('saving native_inference clears stt_bridge fields so STT route blockers release', () => {
    const config = makeAudioConfig({
      enabled: true,
      state: 'available',
      mode: 'stt_bridge',
      stt_route_id: sttRouteWhisper.id,
      model_id: textAnalysisModel.id,
      thinking_level: 'medium',
      default_language: 'en',
      default_prompt: 'Meeting notes',
      max_audio_duration_sec: 300,
    })
    const saved = normalizeAudioConfig(config)
    const draft = createAudioDraft(config)
    draft.mode = 'native_inference'
    draft.nativeModelId = nativeAudioModel.id
    draft.nativeThinkingLevel = 'medium'

    expect(buildAudioSavePayload(saved, draft)).toEqual({
      enabled: true,
      mode: 'native_inference',
      model_id: nativeAudioModel.id,
      thinking_level: 'medium',
      stt_route_id: null,
      default_language: null,
      default_prompt: null,
      max_audio_duration_sec: null,
    })
  })

  test('toggling enabled preserves saved stt_bridge configuration even when unavailable', () => {
    const config = makeAudioConfig({
      enabled: true,
      state: 'unavailable',
      mode: 'stt_bridge',
      stt_route_id: 'removed-stt-route',
      model_id: textAnalysisModel.id,
      thinking_level: 'medium',
      default_language: 'zh',
      default_prompt: 'Glossary',
      max_audio_duration_sec: 120,
      eligible_stt_routes: [],
    })
    const saved = normalizeAudioConfig(config)

    // Saved config is unavailable, so re-enabling would be blocked, while disabling preserves every saved field.
    expect(isAudioSavedBindingReady(saved)).toBe(false)
    expect(buildAudioTogglePayload(saved, false)).toEqual({
      enabled: false,
      mode: 'stt_bridge',
      model_id: textAnalysisModel.id,
      thinking_level: 'medium',
      stt_route_id: 'removed-stt-route',
      default_language: 'zh',
      default_prompt: 'Glossary',
      max_audio_duration_sec: 120,
    })
  })

  test('detects empty eligible STT routes and empty text analysis models cleanly', () => {
    const emptyConfig = makeAudioConfig({
      enabled: false,
      mode: 'stt_bridge',
      stt_route_id: sttRouteWhisper.id,
      model_id: textAnalysisModel.id,
      thinking_level: 'medium',
      eligible_stt_routes: [],
      eligible_text_models: [],
    })
    const saved = normalizeAudioConfig(emptyConfig)
    const draft = createAudioDraft(emptyConfig)
    const validation = validateAudioDraft(saved, draft)

    expect(isAudioSavedBindingReady(saved)).toBe(false)
    expect(validation.sttRouteUnavailable).toBe(true)
    expect(validation.modelUnavailable).toBe(true)
    expect(validation.valid).toBe(false)

    // While disabled, clearing invalid selections is allowed so users can clean up stale bindings.
    draft.sttRouteId = ''
    draft.analysisModelId = ''
    draft.analysisThinkingLevel = ''
    expect(validateAudioDraft(saved, draft).canSave).toBe(true)
  })

  test('parses and validates max_audio_duration_sec positive integer constraints', () => {
    expect(parseMaxAudioDurationSec('')).toEqual({ valid: true, value: null })
    expect(parseMaxAudioDurationSec('   ')).toEqual({ valid: true, value: null })
    expect(parseMaxAudioDurationSec(null)).toEqual({ valid: true, value: null })
    expect(parseMaxAudioDurationSec('1')).toEqual({ valid: true, value: 1 })
    expect(parseMaxAudioDurationSec(300)).toEqual({ valid: true, value: 300 })
    expect(parseMaxAudioDurationSec(' 3600 ')).toEqual({ valid: true, value: 3600 })
    expect(parseMaxAudioDurationSec('4294967295')).toEqual({ valid: true, value: 4294967295 })

    for (const invalid of ['0', 0, -5, '-5', '12.5', 12.5, '1e3', 'abc', '4294967296']) {
      expect(parseMaxAudioDurationSec(invalid)).toEqual({ valid: false, value: null })
    }

    const config = makeAudioConfig({
      enabled: false,
      mode: 'stt_bridge',
      stt_route_id: sttRouteWhisper.id,
      model_id: textAnalysisModel.id,
      thinking_level: 'medium',
    })
    const saved = normalizeAudioConfig(config)
    const draft = createAudioDraft(config)
    draft.maxAudioDurationSecText = '0'

    const validation = validateAudioDraft(saved, draft)
    expect(validation.hasChanges).toBe(true)
    expect(validation.durationInvalid).toBe(true)
    expect(validation.canSave).toBe(false)
  })

  test('maps STT routes and text models to SearchCombobox options with monospace model_id details', () => {
    expect(logicalModelOption(sttRouteWhisper)).toEqual({
      value: 'route-stt-whisper',
      label: 'Whisper Large v3',
      detail: 'whisper-large-v3',
      keywords: ['whisper-large-v3'],
      technical: false,
    })

    expect(logicalModelOption({ id: 'route-raw', model_id: 'whisper-1', display_name: 'whisper-1' })).toEqual({
      value: 'route-raw',
      label: 'whisper-1',
      detail: undefined,
      keywords: ['whisper-1'],
      technical: true,
    })
  })

  test('maps media understanding state to status indicator tones', () => {
    expect(audioStateTone('available')).toBe('healthy')
    expect(audioStateTone('unavailable')).toBe('warning')
    expect(audioStateTone('disabled')).toBe('neutral')
  })

  test('localizes STT bridge backend error codes in English and Chinese', () => {
    const requiredErr = { code: 'MEDIA_UNDERSTANDING_STT_ROUTE_REQUIRED', message: 'raw required' }
    const unavailableErr = { code: 'MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE', message: 'raw unavailable' }

    expect(localizeBackendErrorMessage(requiredErr, 'en-US')).toContain('audio transcription route')
    expect(localizeBackendErrorMessage(requiredErr, 'zh-CN')).toContain('语音转写路由')

    expect(localizeBackendErrorMessage(unavailableErr, 'en-US')).toContain('Audio Transcription')
    expect(localizeBackendErrorMessage(unavailableErr, 'zh-CN')).toContain('语音转写')
    expect(localizeBackendErrorMessage(unavailableErr, 'en-US')).not.toContain('audio_transcription')
    expect(localizeBackendErrorMessage(unavailableErr, 'zh-CN')).not.toContain('audio_transcription')
  })
})
