import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import { extractBackendErrorCode, localizeBackendErrorMessage } from '#lib/backend-error.js'
import type {
  MediaGenerationCapabilityConfig,
  MediaGenerationConfig,
  MediaGenerationConfigView,
  MediaGenerationKind,
  MediaGenerationValidation,
} from '#lib/types.js'

export const mediaGenerationKinds: readonly MediaGenerationKind[] = ['image', 'speech']

export function isAnyMediaGenerationEnabled(view: MediaGenerationConfigView | MediaGenerationConfig): boolean {
  const config = 'config' in view ? view.config : view
  return config.image.enabled || config.speech.enabled
}

/** Turning off is always allowed; turning on requires server-confirmed eligible models. */
export function canToggleCapability(
  capability: MediaGenerationCapabilityConfig,
  validation: MediaGenerationValidation | undefined,
  nextEnabled: boolean,
): boolean {
  if (nextEnabled === capability.enabled) return false
  if (!nextEnabled) return true
  return validation?.valid === true
}

/** Missing candidates need an alert only when the capability is enabled. */
export function hasActionableValidationIssue(
  capability: MediaGenerationCapabilityConfig,
  validation: MediaGenerationValidation | undefined,
): boolean {
  if (!validation || validation.valid) return false
  return capability.enabled
}

/** Produces an enabled-only update without changing the sibling capability. */
export function withCapabilityEnabled(
  config: MediaGenerationConfig,
  kind: MediaGenerationKind,
  enabled: boolean,
): MediaGenerationConfig {
  return { ...config, [kind]: { enabled } }
}

function localizeKindCode(kind: MediaGenerationKind, code: string, locale: Locale): string | null {
  const options = { locale }
  if (kind === 'image') {
    switch (code) {
      case 'media_generation_no_eligible_routes':
        return m.media_generation_image_no_eligible_routes({}, options)
      case 'media_generation_route_disabled':
        return m.media_generation_image_route_disabled({}, options)
      case 'media_generation_route_purpose_mismatch':
        return m.media_generation_image_route_purpose_mismatch({}, options)
      case 'media_generation_targets_missing':
        return m.media_generation_image_targets_missing({}, options)
      case 'media_generation_targets_purpose_mismatch':
        return m.media_generation_image_targets_purpose_mismatch({}, options)
      case 'media_generation_provider_missing':
        return m.media_generation_image_provider_missing({}, options)
      case 'media_generation_target_incompatible':
        return m.media_generation_image_target_incompatible({}, options)
      default:
        return null
    }
  }
  switch (code) {
    case 'media_generation_no_eligible_routes':
      return m.media_generation_speech_no_eligible_routes({}, options)
    case 'media_generation_route_disabled':
      return m.media_generation_speech_route_disabled({}, options)
    case 'media_generation_route_purpose_mismatch':
      return m.media_generation_speech_route_purpose_mismatch({}, options)
    case 'media_generation_targets_missing':
      return m.media_generation_speech_targets_missing({}, options)
    case 'media_generation_targets_purpose_mismatch':
      return m.media_generation_speech_targets_purpose_mismatch({}, options)
    case 'media_generation_provider_missing':
      return m.media_generation_speech_provider_missing({}, options)
    case 'media_generation_target_incompatible':
      return m.media_generation_speech_target_incompatible({}, options)
    default:
      return null
  }
}

/** Localizes candidate validation or execution errors for the selected media kind. */
export function localizeMediaGenerationValidation(
  kind: MediaGenerationKind,
  validation: MediaGenerationValidation | undefined,
  locale: Locale = getLocale(),
): string {
  if (!validation || validation.valid) return ''
  if (!validation.code) return m.console_chat_request_failed({}, { locale })
  const localized = localizeKindCode(kind, validation.code, locale)
  if (localized) return localized
  return mediaFailure(validation.code, locale)
}

/** Configuration reads have no capability kind. Never forward upstream diagnostics. */
export function localizeMediaGenerationError(
  kind: MediaGenerationKind | null,
  error: unknown,
  locale: Locale = getLocale(),
): string {
  const code = extractBackendErrorCode(error)
  if (kind && code) {
    const localized = localizeKindCode(kind, code, locale)
    if (localized) return localized
  }
  return mediaFailure(code, locale)
}

function mediaFailure(code: string | undefined | null, locale: Locale): string {
  switch (code) {
    case 'media_generation_config_invalid':
    case 'media_generation_config_unavailable':
    case 'CONFIG_CONFLICT':
    case 'OPERATION_COMMITTED':
    case 'unauthorized':
    case 'forbidden':
      return localizeBackendErrorMessage({ code }, locale)
    default:
      return m.console_chat_request_failed({}, { locale })
  }
}

export interface MediaGenerationSectionStateInput {
  kind: MediaGenerationKind
  capability: MediaGenerationCapabilityConfig
  validation: MediaGenerationValidation
  eligibleRoutesLoaded: boolean
  eligibleRoutesError: boolean
  eligibleRouteCount: number
  busy: boolean
  locale?: Locale
}

/** Display state never treats unloaded, failed, or empty candidate queries as available. */
export interface MediaGenerationSectionState {
  toggleDisabled: boolean
  enableDescription: string | undefined
  validationMessage: string
  showValidationAlert: boolean
}

/** Combines server validation and current candidate loading state without changing saved enablement. */
export function deriveMediaGenerationSectionState(
  input: MediaGenerationSectionStateInput,
): MediaGenerationSectionState {
  const { kind, capability, validation, eligibleRoutesLoaded, eligibleRoutesError, eligibleRouteCount, busy } = input
  const locale = input.locale ?? getLocale()
  const candidatesAvailable = eligibleRoutesLoaded && !eligibleRoutesError && eligibleRouteCount > 0
  const canEnable = validation.valid && candidatesAvailable
  const validationMessage = localizeMediaGenerationValidation(kind, validation, locale)
  let enableDescription: string | undefined
  if (!capability.enabled && !canEnable) {
    enableDescription = eligibleRoutesError
      ? kind === 'image'
        ? m.media_generation_image_routes_not_loaded({}, { locale })
        : m.media_generation_speech_routes_not_loaded({}, { locale })
      : !eligibleRoutesLoaded
        ? m.media_generation_routes_loading({}, { locale })
        : kind === 'image'
          ? m.media_generation_image_enable_prerequisite({}, { locale })
          : m.media_generation_speech_enable_prerequisite({}, { locale })
  }
  return {
    toggleDisabled: busy || (!capability.enabled && !canEnable),
    enableDescription,
    validationMessage,
    showValidationAlert: hasActionableValidationIssue(capability, validation) && Boolean(validationMessage),
  }
}
