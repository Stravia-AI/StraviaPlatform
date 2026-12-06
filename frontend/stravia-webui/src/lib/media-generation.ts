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

export function isCapabilityConfigurationValid(
  capability: MediaGenerationCapabilityConfig,
  validation: MediaGenerationValidation | undefined,
): boolean {
  return Boolean(validation?.valid && capability.route_id)
}

/**
 * 关闭已启用子能力始终允许（即便当前保存的路由已失效）；
 * 启用子能力必须已有通过验证的已保存路由。
 */
export function canToggleCapability(
  capability: MediaGenerationCapabilityConfig,
  validation: MediaGenerationValidation | undefined,
  nextEnabled: boolean,
): boolean {
  if (nextEnabled === capability.enabled) return false
  if (!nextEnabled) return true
  return isCapabilityConfigurationValid(capability, validation)
}

/** 未选择路由且处于关闭状态属于普通未配置，不显示异常提示；已绑定或已启用但无效时才需要就地告警。 */
export function hasActionableValidationIssue(
  capability: MediaGenerationCapabilityConfig,
  validation: MediaGenerationValidation | undefined,
): boolean {
  if (!validation || validation.valid) return false
  return Boolean(capability.route_id || capability.enabled)
}

export function withCapabilityEnabled(
  config: MediaGenerationConfig,
  kind: MediaGenerationKind,
  enabled: boolean,
): MediaGenerationConfig {
  return { ...config, [kind]: { ...config[kind], enabled } }
}

export function withCapabilityRoute(
  config: MediaGenerationConfig,
  kind: MediaGenerationKind,
  routeId: string | null,
): MediaGenerationConfig {
  return { ...config, [kind]: { enabled: config[kind].enabled && Boolean(routeId), route_id: routeId } }
}

function localizeKindCode(kind: MediaGenerationKind, code: string, locale: Locale): string | null {
  const options = { locale }
  if (kind === 'image') {
    switch (code) {
      case 'media_generation_route_missing':
        return m.media_generation_image_route_required({}, options)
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
    case 'media_generation_route_missing':
      return m.media_generation_speech_route_required({}, options)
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

export function localizeMediaGenerationValidation(
  kind: MediaGenerationKind,
  validation: MediaGenerationValidation | undefined,
  locale: Locale = getLocale(),
): string {
  if (!validation || validation.valid) return ''
  if (!validation.code) return validation.message?.trim() ?? ''
  const localized = localizeKindCode(kind, validation.code, locale)
  if (localized) return localized
  return localizeBackendErrorMessage({ code: validation.code, message: validation.message ?? undefined }, locale)
}

export function localizeMediaGenerationError(
  kind: MediaGenerationKind,
  error: unknown,
  locale: Locale = getLocale(),
): string {
  const code = extractBackendErrorCode(error)
  if (code) {
    const localized = localizeKindCode(kind, code, locale)
    if (localized) return localized
  }
  return localizeBackendErrorMessage(error, locale)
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

export interface MediaGenerationSectionState {
  savedConfigurationValid: boolean
  toggleDisabled: boolean
  enableDescription: string | undefined
  validationMessage: string
  showValidationAlert: boolean
  validationAlertVariant: 'destructive' | 'warning'
  showEmptyRoutesDescription: boolean
  showAddModelLink: boolean
  comboboxDisabled: boolean
}

export function deriveMediaGenerationSectionState(
  input: MediaGenerationSectionStateInput,
): MediaGenerationSectionState {
  const { kind, capability, validation, eligibleRoutesLoaded, eligibleRoutesError, eligibleRouteCount, busy } = input
  const locale = input.locale ?? getLocale()
  const savedRouteId = capability.route_id ?? null
  const savedConfigurationValid = isCapabilityConfigurationValid(capability, validation)
  const toggleDisabled = busy || (!capability.enabled && !savedConfigurationValid)
  const validationMessage = localizeMediaGenerationValidation(kind, validation, locale)
  const showValidationAlert = hasActionableValidationIssue(capability, validation) && Boolean(validationMessage)
  const emptyCandidates = eligibleRoutesLoaded && eligibleRouteCount === 0

  let enableDescription: string | undefined
  if (!capability.enabled && !savedConfigurationValid) {
    enableDescription = savedRouteId
      ? m.common_enable_requires_saved_settings({}, { locale })
      : kind === 'image'
        ? m.media_generation_image_route_required({}, { locale })
        : m.media_generation_speech_route_required({}, { locale })
  }

  return {
    savedConfigurationValid,
    toggleDisabled,
    enableDescription,
    validationMessage,
    showValidationAlert,
    validationAlertVariant: capability.enabled ? 'destructive' : 'warning',
    showEmptyRoutesDescription: emptyCandidates && !savedRouteId,
    showAddModelLink: emptyCandidates,
    comboboxDisabled: busy || eligibleRoutesError || eligibleRouteCount === 0,
  }
}
