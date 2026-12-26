import { describe, expect, test } from 'bun:test'

import {
  canToggleCapability,
  deriveMediaGenerationSectionState,
  hasActionableValidationIssue,
  isAnyMediaGenerationEnabled,
  localizeMediaGenerationError,
  localizeMediaGenerationValidation,
  mediaGenerationKinds,
  withCapabilityEnabled,
} from '../src/lib/media-generation'
import type { MediaGenerationConfig, MediaGenerationValidation } from '../src/lib/types/media-generation'

test('configuration and candidate reads hide diagnostics from unrelated error domains', () => {
  for (const kind of [null, ...mediaGenerationKinds]) {
    for (const code of ['invalid_input', 'WEB_PROVIDER_UNAVAILABLE']) {
      const error = Object.assign(new Error('private detail'), { code, status: 400 })
      expect(localizeMediaGenerationError(kind, error, 'en-US')).toBe('The request failed.')
    }
  }
})

test('media generation unavailability uses the localized server code', () => {
  const error = { code: 'media_generation_unavailable', message: 'private' }
  expect(localizeMediaGenerationError(null, error, 'en-US')).toContain('Media generation configuration is unavailable')
  expect(localizeMediaGenerationError('speech', error, 'zh-CN')).toContain('媒体生成配置当前不可用')
})

test('unknown validation diagnostics are not displayed', () => {
  for (const code of [
    null,
    'HTTP_502',
    'unknown',
    'invalid_input',
    'WEB_PROVIDER_UNAVAILABLE',
    'PROVIDER_MODEL_INVALID_CHANGES',
  ]) {
    const message = localizeMediaGenerationValidation('speech', { valid: false, code, message: 'RAW' })
    expect(message).not.toContain('RAW')
    expect(message).not.toContain('HTTP_502')
    expect(localizeMediaGenerationError('speech', { code, message: 'RAW', params: { error: 'RAW' } })).not.toContain(
      'RAW',
    )
  }
})
const validValidation: MediaGenerationValidation = { valid: true, code: null, message: null }
const missingValidation: MediaGenerationValidation = {
  valid: false,
  code: 'media_generation_no_eligible_routes',
  message: null,
}

describe('media generation enabled-only configuration', () => {
  test('reports either capability enabled without requiring a model binding', () => {
    const config: MediaGenerationConfig = { image: { enabled: false }, speech: { enabled: false } }
    expect(isAnyMediaGenerationEnabled(config)).toBe(false)
    expect(isAnyMediaGenerationEnabled(withCapabilityEnabled(config, 'image', true))).toBe(true)
    expect(isAnyMediaGenerationEnabled(withCapabilityEnabled(config, 'speech', true))).toBe(true)
    expect(
      isAnyMediaGenerationEnabled({
        revision: 1,
        config: { image: { enabled: false }, speech: { enabled: true } },
        validation: { image: missingValidation, speech: missingValidation },
      }),
    ).toBe(true)
  })

  test('toggling a capability preserves the sibling enabled state', () => {
    const initial: MediaGenerationConfig = { image: { enabled: true }, speech: { enabled: false } }
    const enabledSpeech = withCapabilityEnabled(initial, 'speech', true)
    expect(enabledSpeech).toEqual({ image: { enabled: true }, speech: { enabled: true } })
    expect(withCapabilityEnabled(enabledSpeech, 'image', false)).toEqual({
      image: { enabled: false },
      speech: { enabled: true },
    })
    expect(initial).toEqual({ image: { enabled: true }, speech: { enabled: false } })
  })

  test('empty candidates block enabling and identify the missing capability', () => {
    for (const kind of mediaGenerationKinds) {
      const state = deriveMediaGenerationSectionState({
        kind,
        capability: { enabled: false },
        validation: missingValidation,
        eligibleRoutesLoaded: true,
        eligibleRoutesError: false,
        eligibleRouteCount: 0,
        busy: false,
        locale: 'en-US',
      })
      expect(state.toggleDisabled).toBe(true)
      expect(state.showValidationAlert).toBe(false)
      expect(state.enableDescription).toBe(
        kind === 'image'
          ? 'Add an eligible image model before enabling image generation.'
          : 'Add an eligible speech model before enabling speech synthesis.',
      )
    }
  })

  test('failed or pending candidates cannot appear available despite previously valid validation', () => {
    for (const failed of [false, true]) {
      const state = deriveMediaGenerationSectionState({
        kind: 'image',
        capability: { enabled: false },
        validation: validValidation,
        eligibleRoutesLoaded: false,
        eligibleRoutesError: failed,
        eligibleRouteCount: 1,
        busy: false,
        locale: 'en-US',
      })
      expect(state.toggleDisabled).toBe(true)
      expect(state.enableDescription).toContain(failed ? 'could not be loaded' : 'Loading')
    }
  })

  test('an enabled capability can be disabled even after all candidates disappear', () => {
    expect(canToggleCapability({ enabled: true }, missingValidation, false)).toBe(true)
    expect(canToggleCapability({ enabled: false }, missingValidation, true)).toBe(false)
    expect(canToggleCapability({ enabled: false }, validValidation, true)).toBe(true)
    expect(hasActionableValidationIssue({ enabled: true }, missingValidation)).toBe(true)
    expect(hasActionableValidationIssue({ enabled: false }, missingValidation)).toBe(false)
    const state = deriveMediaGenerationSectionState({
      kind: 'speech',
      capability: { enabled: true },
      validation: missingValidation,
      eligibleRoutesLoaded: true,
      eligibleRoutesError: false,
      eligibleRouteCount: 0,
      busy: false,
      locale: 'en-US',
    })
    expect(state.toggleDisabled).toBe(false)
    expect(state.showValidationAlert).toBe(true)
    expect(state.validationMessage).toContain('speech models')
  })

  test('localizes candidate validation and execution errors for both kinds and locales', () => {
    const codes = [
      'media_generation_no_eligible_routes',
      'media_generation_route_disabled',
      'media_generation_route_purpose_mismatch',
      'media_generation_targets_missing',
      'media_generation_targets_purpose_mismatch',
      'media_generation_provider_missing',
      'media_generation_target_incompatible',
    ]
    for (const locale of ['en-US', 'zh-CN'] as const) {
      for (const code of codes) {
        const image = localizeMediaGenerationValidation('image', { valid: false, code, message: 'RAW' }, locale)
        const speech = localizeMediaGenerationValidation('speech', { valid: false, code, message: 'RAW' }, locale)
        expect(image).not.toContain('RAW')
        expect(speech).not.toContain('RAW')
        expect(image).not.toBe(speech)
        expect(localizeMediaGenerationError('speech', { code, message: 'RAW' }, locale)).toBe(speech)
      }
    }
  })
})
