import { describe, expect, test } from 'bun:test'

import { isRouteBindingError, localizeBackendErrorMessage } from '../src/lib/backend-error'
import {
  canToggleCapability,
  deriveMediaGenerationSectionState,
  hasActionableValidationIssue,
  isAnyMediaGenerationEnabled,
  localizeMediaGenerationError,
  localizeMediaGenerationValidation,
  mediaGenerationKinds,
  withCapabilityEnabled,
  withCapabilityRoute,
} from '../src/lib/media-generation'
import type { MediaGenerationConfig, MediaGenerationValidation } from '../src/lib/types/media-generation'

const validValidation: MediaGenerationValidation = { valid: true, code: null, message: null }
const missingValidation: MediaGenerationValidation = {
  valid: false,
  code: 'media_generation_route_missing',
  message: null,
}

describe('media generation grouped { image, speech } state & mutations', () => {
  test('renders both symmetric capability kinds in order', () => {
    expect(mediaGenerationKinds).toEqual(['image', 'speech'])
  })

  test('reports media generation enabled whenever either image or speech is enabled', () => {
    const base: MediaGenerationConfig = {
      image: { enabled: false, route_id: null },
      speech: { enabled: false, route_id: null },
    }
    expect(isAnyMediaGenerationEnabled(base)).toBe(false)
    expect(isAnyMediaGenerationEnabled(withCapabilityEnabled(base, 'image', true))).toBe(true)
    expect(isAnyMediaGenerationEnabled(withCapabilityEnabled(base, 'speech', true))).toBe(true)
    expect(
      isAnyMediaGenerationEnabled({
        config: { image: { enabled: false, route_id: 'img-1' }, speech: { enabled: true, route_id: 'tts-1' } },
        validation: { image: validValidation, speech: validValidation },
      }),
    ).toBe(true)
  })

  test('toggling or updating one capability preserves the sibling capability untouched', () => {
    const initial: MediaGenerationConfig = {
      image: { enabled: true, route_id: 'img-route' },
      speech: { enabled: false, route_id: 'speech-route' },
    }

    const enabledSpeech = withCapabilityEnabled(initial, 'speech', true)
    expect(enabledSpeech).toEqual({
      image: { enabled: true, route_id: 'img-route' },
      speech: { enabled: true, route_id: 'speech-route' },
    })

    const switchedSpeech = withCapabilityRoute(enabledSpeech, 'speech', 'speech-route-2')
    expect(switchedSpeech).toEqual({
      image: { enabled: true, route_id: 'img-route' },
      speech: { enabled: true, route_id: 'speech-route-2' },
    })

    const unlinkedImage = withCapabilityRoute(switchedSpeech, 'image', null)
    expect(unlinkedImage).toEqual({
      image: { enabled: false, route_id: null },
      speech: { enabled: true, route_id: 'speech-route-2' },
    })

    const unlinkedSpeech = withCapabilityRoute(switchedSpeech, 'speech', null)
    expect(unlinkedSpeech).toEqual({
      image: { enabled: true, route_id: 'img-route' },
      speech: { enabled: false, route_id: null },
    })
  })

  test('empty eligible routes state guides users to add a model and disables combobox and toggle', () => {
    for (const kind of mediaGenerationKinds) {
      const state = deriveMediaGenerationSectionState({
        kind,
        capability: { enabled: false, route_id: null },
        validation: missingValidation,
        eligibleRoutesLoaded: true,
        eligibleRoutesError: false,
        eligibleRouteCount: 0,
        busy: false,
        locale: 'en-US',
      })

      expect(state.savedConfigurationValid).toBe(false)
      expect(state.toggleDisabled).toBe(true)
      expect(state.showEmptyRoutesDescription).toBe(true)
      expect(state.showAddModelLink).toBe(true)
      expect(state.comboboxDisabled).toBe(true)
      expect(state.showValidationAlert).toBe(false)
      expect(state.enableDescription).toContain(kind === 'image' ? 'image route' : 'speech route')
    }
  })

  test('invalid saved route shows inline alert independently and still allows disabling when enabled', () => {
    const disabledRouteValidation: MediaGenerationValidation = {
      valid: false,
      code: 'media_generation_route_disabled',
      message: 'Enable the selected route',
    }

    // Enabled + invalid: destructive alert AND switch stays enabled so user can turn it off.
    expect(canToggleCapability({ enabled: true, route_id: 'broken-tts' }, disabledRouteValidation, false)).toBe(true)
    expect(canToggleCapability({ enabled: false, route_id: 'broken-tts' }, disabledRouteValidation, true)).toBe(false)
    expect(hasActionableValidationIssue({ enabled: true, route_id: 'broken-tts' }, disabledRouteValidation)).toBe(true)
    expect(hasActionableValidationIssue({ enabled: false, route_id: null }, missingValidation)).toBe(false)

    const enabledInvalid = deriveMediaGenerationSectionState({
      kind: 'speech',
      capability: { enabled: true, route_id: 'broken-tts' },
      validation: disabledRouteValidation,
      eligibleRoutesLoaded: true,
      eligibleRoutesError: false,
      eligibleRouteCount: 1,
      busy: false,
      locale: 'en-US',
    })
    expect(enabledInvalid.toggleDisabled).toBe(false)
    expect(enabledInvalid.showValidationAlert).toBe(true)
    expect(enabledInvalid.validationAlertVariant).toBe('destructive')
    expect(enabledInvalid.validationMessage).toContain('speech route is disabled')
    expect(enabledInvalid.enableDescription).toBeUndefined()

    // Disabled + invalid saved route: warning alert, switch blocked with prerequisite note, combobox still usable to replace.
    const disabledInvalid = deriveMediaGenerationSectionState({
      kind: 'speech',
      capability: { enabled: false, route_id: 'broken-tts' },
      validation: disabledRouteValidation,
      eligibleRoutesLoaded: true,
      eligibleRoutesError: false,
      eligibleRouteCount: 1,
      busy: false,
      locale: 'en-US',
    })
    expect(disabledInvalid.toggleDisabled).toBe(true)
    expect(disabledInvalid.showValidationAlert).toBe(true)
    expect(disabledInvalid.validationAlertVariant).toBe('warning')
    expect(disabledInvalid.comboboxDisabled).toBe(false)
    expect(disabledInvalid.enableDescription).toBeTruthy()
  })

  test('localizes validation and mutation errors with modality-specific wording in en-US and zh-CN', () => {
    const codes = [
      'media_generation_route_missing',
      'media_generation_route_disabled',
      'media_generation_route_purpose_mismatch',
      'media_generation_targets_missing',
      'media_generation_targets_purpose_mismatch',
      'media_generation_provider_missing',
      'media_generation_target_incompatible',
    ]

    for (const locale of ['en-US', 'zh-CN'] as const) {
      for (const code of codes) {
        const imageMsg = localizeMediaGenerationValidation('image', { valid: false, code, message: 'RAW' }, locale)
        const speechMsg = localizeMediaGenerationValidation('speech', { valid: false, code, message: 'RAW' }, locale)
        expect(imageMsg).not.toContain('RAW')
        expect(speechMsg).not.toContain('RAW')
        expect(imageMsg).not.toBe(speechMsg)
        expect(localizeMediaGenerationError('speech', { code, message: 'RAW' }, locale)).toBe(speechMsg)
      }
      expect(
        localizeMediaGenerationValidation(
          'speech',
          { valid: false, code: 'media_generation_route_disabled', message: null },
          locale,
        ),
      ).toContain(locale === 'zh-CN' ? '语音' : 'speech')
      expect(
        localizeMediaGenerationValidation(
          'image',
          { valid: false, code: 'media_generation_route_disabled', message: null },
          locale,
        ),
      ).toContain(locale === 'zh-CN' ? '图片' : 'image')
    }
  })

  test('recognizes 409 resource_in_use media_generation blockers as route binding errors', () => {
    const speechBlockerError = {
      code: 'resource_in_use',
      message: 'Unbind this Route in Media Generation configuration before changing its purpose',
      params: { blockers: [{ kind: 'media_generation', id: 'speech', name: 'Media Generation (Speech)' }] },
    }
    expect(isRouteBindingError(speechBlockerError)).toBe(true)
    expect(localizeBackendErrorMessage(speechBlockerError, 'en-US')).toContain('Speech synthesis still uses')
    expect(localizeBackendErrorMessage(speechBlockerError, 'zh-CN')).toContain('语音合成仍绑定此路由')

    const imageBlockerError = {
      code: 'resource_in_use',
      message: 'Unbind this Route in Media Generation configuration before changing its purpose',
      params: { blockers: [{ kind: 'media_generation', id: 'image', name: 'Media Generation (Image)' }] },
    }
    expect(isRouteBindingError(imageBlockerError)).toBe(true)
    expect(localizeBackendErrorMessage(imageBlockerError, 'en-US')).toContain('Image generation still uses')
    expect(localizeBackendErrorMessage(imageBlockerError, 'zh-CN')).toContain('图片生成仍绑定此路由')
  })
})
