import * as m from '#lib/paraglide/messages.js'
import { formatList } from '#lib/format.js'
import { routePurposeLabels } from '#lib/logical-model.js'
import { routePurposes } from '#lib/types/route.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'

type ErrorPayload = { code?: string; message?: string; error?: string; params?: Record<string, unknown> }

function extractRawErrorMessage(error: unknown): string {
  if (typeof error === 'string') return error
  if (error instanceof Error && typeof error.message === 'string') return error.message
  if (error && typeof error === 'object') {
    const obj = error as Record<string, unknown>
    if (typeof obj.message === 'string') return obj.message
    if (typeof obj.error === 'string') return obj.error
  }
  return String(error)
}

function parseErrorPayload(raw: string): ErrorPayload | null {
  const text = raw.trim()
  if (!text.startsWith('{') || !text.endsWith('}')) return null
  try {
    const parsed = JSON.parse(text) as ErrorPayload
    if (!parsed || typeof parsed !== 'object') return null
    return parsed
  } catch {
    return null
  }
}

function extractName(params?: Record<string, unknown>) {
  if (!params || typeof params !== 'object') return ''
  const value = params.name
  return typeof value === 'string' ? value : ''
}

function extractRouteId(params?: Record<string, unknown>) {
  if (!params || typeof params !== 'object') return ''
  const value = params.route_id
  return typeof value === 'string' ? value : ''
}

function extractRouteCount(params?: Record<string, unknown>) {
  if (!params || typeof params !== 'object') return 0
  const value = params.routeCount
  return typeof value === 'number' && Number.isFinite(value) ? value : 0
}

function extractProtocol(params?: Record<string, unknown>) {
  if (!params || typeof params !== 'object') return ''
  const value = params.protocol
  return typeof value === 'string' ? value : ''
}

function extractModel(params?: Record<string, unknown>) {
  if (!params || typeof params !== 'object') return ''
  const value = params.model
  return typeof value === 'string' ? value : ''
}

function extractString(params: Record<string, unknown> | undefined, key: string): string {
  const value = params?.[key]
  return typeof value === 'string' ? value : ''
}

function extractStringArray(params: Record<string, unknown> | undefined, key: string): string[] {
  const value = params?.[key]
  if (!Array.isArray(value)) return []
  return value.filter((item): item is string => typeof item === 'string' && item.length > 0)
}

function extractNamedStrings(
  params: Record<string, unknown> | undefined,
  listKey: string,
  fallbackKey: string,
): string[] {
  const values = extractStringArray(params, listKey)
  if (values.length > 0) return values
  const fallback = extractString(params, fallbackKey)
  return fallback ? [fallback] : []
}

function thinkingControlKindLabel(kind: string, locale: Locale): string {
  switch (kind) {
    case 'effort':
      return m.model_editor_thinking_effort({}, { locale })
    case 'hidden':
      return m.model_editor_thinking_hidden({}, { locale })
    default:
      return kind
  }
}

function resolveErrorPayload(error: unknown): { raw: string; payload: ErrorPayload | null; trustedDetail: boolean } {
  const raw = extractRawErrorMessage(error)
  const direct =
    error && typeof error === 'object' && typeof (error as ErrorPayload).code === 'string'
      ? (error as ErrorPayload)
      : null
  if (direct) return { raw, payload: direct, trustedDetail: true }
  const parsed = parseErrorPayload(raw)
  if (error instanceof Error && 'status' in error) {
    // HTTP 错误正文中的 JSON 只提取静态错误码，不信任其中的自由文本或参数，防止内部诊断透传到 UI。
    return {
      raw,
      payload: typeof parsed?.code === 'string' && parsed.code.length > 0 ? { code: parsed.code } : null,
      trustedDetail: false,
    }
  }
  return { raw, payload: parsed, trustedDetail: true }
}

/** 从批量绑定错误中读取提交数组的零基位置；不把整批或无效错误归到某一行。 */
export function batchBindErrorIndex(error: unknown): number | null {
  const index = resolveErrorPayload(error).payload?.params?.item_index
  return typeof index === 'number' && Number.isSafeInteger(index) && index >= 0 ? index : null
}

export function extractBackendErrorCode(error: unknown): string | null {
  const code = resolveErrorPayload(error).payload?.code
  return typeof code === 'string' && code.length > 0 ? code : null
}

export function isPlatformLlmSetupError(error: unknown): boolean {
  const code = resolveErrorPayload(error).payload?.code
  return code === 'platform_llm_not_configured' || code === 'platform_llm_route_unavailable'
}
export function unrepresentableThinkingTarget(error: unknown): { providerId: string; modelId: string } | null {
  const payload = resolveErrorPayload(error).payload
  if (payload?.code !== 'THINKING_CONTROL_UNREPRESENTABLE') return null
  const providerId = extractString(payload.params, 'provider_id')
  const modelId = extractString(payload.params, 'model_id')
  if (!providerId || !modelId) return null
  return { providerId, modelId }
}

// 目录选择过期:服务/渠道被新 revision 移除,或渠道指纹变更。
// 这类失败重试不可能成功,调用方应刷新服务列表并让用户重新选择。
export function catalogSelectionStale(error: unknown): boolean {
  const code = resolveErrorPayload(error).payload?.code
  return (
    code === 'CATALOG_PROVIDER_NOT_FOUND' ||
    code === 'CATALOG_CHANNEL_NOT_FOUND' ||
    code === 'CATALOG_FINGERPRINT_STALE'
  )
}

export function localizeMarketplaceError(error: unknown, locale: Locale = getLocale()): string {
  const options = { locale }
  switch (resolveErrorPayload(error).payload?.code) {
    case 'retired_channel_in_use':
      return m.market_auto_update_retired_channel({}, options)
    case 'data_reset_required':
      return m.market_auto_update_data_reset({}, options)
    case 'network_permission_expansion':
      return m.market_auto_update_network_expansion({}, options)
    case 'host_incompatible':
    case 'newer_host':
      return m.market_auto_update_host_reason({}, options)
    case 'source_changed':
      return m.market_auto_update_source_changed({}, options)
    case 'not_cataloged':
      return m.plugin_sources_error_not_cataloged({}, options)
    case 'key_changed':
      return m.plugin_sources_error_key_changed({}, options)
    case 'rate_limited':
      return m.plugin_sources_error_rate_limited({}, options)
    case 'network':
      return m.plugin_sources_error_network({}, options)
    case 'signature_invalid':
      return m.plugin_sources_error_signature_invalid({}, options)
    case 'source_identity_changed':
      return m.plugin_sources_error_identity({}, options)
    case 'version_conflict':
      return m.market_error_version_conflict({}, options)
    case 'incompatible':
      return m.market_error_incompatible({}, options)
    case 'artifact_corrupt':
      return m.market_error_artifact_corrupt({}, options)
    case 'install_failed':
      return m.market_error_install_failed({}, options)
    case 'preview_expired':
      return m.market_error_preview_expired({}, options)
    case 'source_disabled':
      return m.market_error_source_disabled({}, options)
    case 'resource_limit':
      return m.market_error_resource_limit({}, options)
    default:
      return localizeBackendErrorMessage(error, locale)
  }
}

function localizeArtifactValidationError(raw: string, options: { locale: Locale }): string | null {
  const normalized = raw.trim().replace(/^invalid Artifact:\s*/i, '')
  switch (normalized) {
    case 'image compression max edge must be between 512 and 4096':
      return m.artifact_image_compression_error_max_edge({}, options)
    case 'image compression JPEG quality must be between 50 and 95':
      return m.artifact_image_compression_error_jpeg_quality({}, options)
    case 'image compression minimum source size exceeds 100 MiB':
      return m.artifact_image_compression_error_min_source({}, options)
    case 'image compression trigger budget must be between 1 MiB and 128 MiB':
      return m.artifact_image_compression_error_trigger_budget({}, options)
    case 'image compression target budget must be at least 1 MiB and at most the trigger budget':
      return m.artifact_image_compression_error_target_budget({}, options)
    case 'image compression recent turns must be at most 10':
      return m.artifact_image_compression_error_keep_recent_turns({}, options)
    default:
      return null
  }
}

export function localizeAccountError(error: unknown, locale: Locale = getLocale()): string {
  return error instanceof Error && error.message === 'invalid spend reset IANA timezone'
    ? m.spend_local_time_invalid({}, { locale })
    : m.account_request_failed({}, { locale })
}

function localizeKnownBackendError(error: unknown, locale: Locale = getLocale()): string | null {
  const { raw, payload, trustedDetail } = resolveErrorPayload(error)

  const options = { locale }
  if (raw === 'invalid spend reset IANA timezone') return m.spend_local_time_invalid({}, options)
  if (!payload?.code || /^HTTP_\d{3}$/.test(payload.code)) {
    return localizeArtifactValidationError(raw, options)
  }

  const name = extractName(payload.params) || m.backend_error_unnamed({}, options)
  switch (payload.code) {
    case 'VENDOR_PLUGIN_INCOMPATIBLE_ABI':
      return m.backend_error_vendor_plugin_incompatible({}, options)
    case 'VENDOR_PLUGIN_REQUIRES_NEWER_HOST':
      return m.backend_error_vendor_plugin_requires_newer_host({}, options)
    case 'invalid_credentials':
      return m.login_invalid_credentials({}, options)
    case 'unauthorized':
      return m.frontend_error_authentication_required({}, options)
    case 'auth_unavailable':
      return m.admin_auth_service_unavailable({}, options)
    case 'invalid_input': {
      const detail = trustedDetail ? (payload.message ?? payload.error ?? '').trim() : ''
      if (detail && detail !== 'invalid_input' && !/^HTTP[ _]\d+$/.test(detail)) {
        return m.backend_error_unknown({ message: detail }, options)
      }
      return m.admin_auth_invalid_input({}, options)
    }
    case 'origin_required':
    case 'origin_mismatch':
    case 'csrf_required':
    case 'json_required':
      return m.admin_auth_request_rejected({}, options)
    case 'invalid_setup_token':
      return m.setup_error_token({}, options)
    case 'setup_unauthorized':
      return m.setup_error_session({}, options)
    case 'setup_complete':
    case 'conflict':
      return m.setup_error_completed({}, options)
    case 'invalid_database_config':
      return m.setup_error_database_config({}, options)
    case 'database_unavailable':
      return m.setup_error_database_connection({}, options)
    case 'config_save_failed':
      return m.setup_error_config_save({}, options)
    case 'gateway_unavailable':
      return m.setup_error_gateway({}, options)
    case 'credential_rules_unavailable':
      return m.credential_protection_catalog_failed({}, options)
    case 'credential_rule_unknown':
      return m.credential_protection_rule_unknown({}, options)
    case 'custom_credential_rule_conflict':
      return m.credential_custom_conflict({}, options)
    case 'credential_disabled_rules_unavailable':
      return m.credential_protection_rules_save_failed({}, options)
    case 'credential_test_failed':
      return m.credential_protection_tester_failed({}, options)
    case 'custom_credential_rule_invalid':
      return m.credential_custom_error_invalid({}, options)
    case 'custom_credential_rule_not_found':
      return m.credential_custom_error_not_found({}, options)
    case 'custom_credential_rule_unavailable':
      return m.credential_custom_error_unavailable({}, options)
    case 'WEB_PROVIDER_UNAVAILABLE': {
      const detail = trustedDetail ? (payload.message ?? (raw.startsWith('{') ? '' : raw)).trim() : ''
      return detail && !/^HTTP \d+$/.test(detail)
        ? m.backend_error_web_provider_unavailable_reason({ reason: detail }, options)
        : m.backend_error_web_provider_unavailable({}, options)
    }
    case 'WEB_PROVIDER_SINGLETON_CONFLICT': {
      const kind = extractString(payload.params, 'kind')
      return kind
        ? m.backend_error_web_provider_singleton_conflict({ kind }, options)
        : m.backend_error_web_provider_singleton_conflict_generic({}, options)
    }
    case 'WEB_PROVIDER_DELETE_FORBIDDEN':
      return m.backend_error_web_provider_delete_forbidden({}, options)
    case 'WEB_PROVIDER_NAME_CONFLICT':
      return m.backend_error_web_provider_name_conflict({ name }, options)
    case 'BATCH_BIND_REFRESH_FAILED':
      return m.provider_batch_refresh_failed({}, options)
    case 'BATCH_BIND_INVALID_SIZE':
      return m.provider_batch_invalid_size({}, options)
    case 'PROVIDER_MODEL_NOT_FOUND':
      return m.backend_error_provider_model_not_found({}, options)
    case 'PROVIDER_MODEL_UNAVAILABLE':
      return m.backend_error_provider_model_unavailable({}, options)
    case 'PROVIDER_MODEL_INVALID_CHANGES': {
      if (!trustedDetail) return m.observation_request_failed({}, options)
      const detail = extractString(payload.params, 'error')

      return m.backend_error_unknown({ message: detail || payload.message || raw }, options)
    }
    case 'PROVIDER_NAME_CONFLICT':
      return m.backend_error_provider_name_conflict({ name }, options)
    case 'ROUTE_ID_CONFLICT':
      return m.backend_error_route_id_conflict({ route_id: extractRouteId(payload.params) }, options)
    case 'ROUTE_NOT_FOUND': {
      const message = m.backend_error_route_create_before_binding({}, options)
      const route_id = extractRouteId(payload.params)
      return route_id ? m.backend_error_route_context({ route_id, message }, options) : message
    }
    case 'ROUTE_PURPOSE_UNCONFIGURED':
    case 'route_purpose_unconfigured': {
      const message = m.backend_error_route_purpose_unconfigured({}, options)
      const route_id = extractRouteId(payload.params)
      return route_id ? m.backend_error_route_context({ route_id, message }, options) : message
    }
    case 'ROUTE_PURPOSE_UNREGISTERED': {
      const provider_id = extractString(payload.params, 'provider_id')
      const worker_id = extractString(payload.params, 'worker_id')
      const engine_id = extractString(payload.params, 'worker_engine_id') || extractString(payload.params, 'engine_id')
      const model_id = extractString(payload.params, 'model_id')
      if (worker_id && engine_id && model_id) {
        return m.backend_error_route_purpose_unregistered_worker({ worker_id, engine_id, model_id }, options)
      }
      return provider_id && model_id
        ? m.backend_error_route_purpose_unregistered_target({ provider_id, model_id }, options)
        : m.backend_error_route_purpose_unregistered({}, options)
    }
    case 'ROUTE_PURPOSE_MISMATCH': {
      const provider_id = extractString(payload.params, 'provider_id')
      const worker_id = extractString(payload.params, 'worker_id')
      const engine_id = extractString(payload.params, 'worker_engine_id') || extractString(payload.params, 'engine_id')
      const model_id = extractString(payload.params, 'model_id')
      const requested = extractString(payload.params, 'purpose')
      const known = routePurposes.find((value) => value === requested)
      const purpose = known ? routePurposeLabels[known]({}, options) : requested
      if (worker_id && engine_id && model_id && purpose) {
        return m.backend_error_route_purpose_mismatch_worker({ worker_id, engine_id, model_id, purpose }, options)
      }
      return provider_id && model_id && purpose
        ? m.backend_error_route_purpose_mismatch_target({ provider_id, model_id, purpose }, options)
        : m.backend_error_route_purpose_mismatch({}, options)
    }
    case 'target_purpose_mismatch':
      return m.backend_error_route_purpose_mismatch({}, options)
    case 'resource_in_use':
      return m.backend_error_resource_in_use({}, options)
    case 'ROUTE_WEB_SEARCH_BOUND': {
      const message = m.backend_error_route_web_search_bound({}, options)
      const route_id = extractRouteId(payload.params)
      return route_id ? m.backend_error_route_context({ route_id, message }, options) : message
    }
    case 'WORKER_NOT_FOUND':
    case 'worker_not_found': {
      const worker_id = extractString(payload.params, 'worker_id')
      return worker_id
        ? m.backend_error_worker_not_found({ worker_id }, options)
        : m.backend_error_worker_not_found_generic({}, options)
    }
    case 'ROUTE_SPACE_MISMATCH':
      return m.route_purpose_text_worker_only({}, options)
    case 'worker_feature_unavailable':
      return m.workers_text_unsupported({}, options)
    case 'model_variant_unavailable':
      return m.workers_text_select_one({}, options)
    case 'model_engine_mismatch':
    case 'model_import_mismatch':
      return m.route_purpose_mismatch({}, options)
    case 'component_preflight_failed':
      return m.workers_comp_preflight_check_llama_fix({}, options)
    case 'worker_offline':
      return m.workers_error_offline({}, options)
    case 'worker_in_reconnect_grace':
      return m.workers_error_reconnecting({}, options)
    case 'worker_not_active':
      return m.workers_error_not_active({}, options)
    case 'worker_revoked':
      return m.workers_error_revoked({}, options)
    case 'worker_delete_disconnect_failed':
      return m.workers_delete_disconnect_failed({}, options)
    case 'worker_switch_not_ready':
      return m.workers_quota_switch_not_ready({}, options)
    case 'worker_switch_stale':
      return m.workers_quota_switch_stale({}, options)
    case 'worker_quota_exceeded':
      return m.workers_error_quota_exceeded({}, options)
    case 'enrollment_token_not_found':
      return m.workers_error_enrollment_token_not_found({}, options)
    case 'component_not_found':
      return m.workers_error_component_not_found({}, options)
    case 'worker_model_not_found':
      return m.backend_error_worker_model_not_found_generic({}, options)
    case 'model_delete_failed':
      return m.workers_error_model_delete_failed({}, options)
    case 'license_acceptance_required':
      return m.workers_error_license_acceptance_required({}, options)
    case 'upstream_unavailable':
      return m.workers_error_upstream_unavailable({}, options)
    case 'hub_repo_not_found':
    case 'model_card_not_found':
      return m.workers_error_hub_repo_not_found({}, options)
    case 'invalid_download_state':
      return m.workers_error_invalid_download_state({}, options)
    case 'download_already_active':
      return m.workers_error_download_already_active({}, options)
    case 'download_job_not_found':
      return m.workers_error_download_job_not_found({}, options)
    case 'WORKER_MODEL_NOT_FOUND': {
      const worker_id = extractString(payload.params, 'worker_id')
      const engine_id = extractString(payload.params, 'worker_engine_id') || extractString(payload.params, 'engine_id')
      const model_id = extractString(payload.params, 'model_id')
      return worker_id && engine_id && model_id
        ? m.backend_error_worker_model_not_found({ worker_id, engine_id, model_id }, options)
        : m.backend_error_worker_model_not_found_generic({}, options)
    }
    case 'WORKER_MODEL_UNAVAILABLE': {
      const worker_id = extractString(payload.params, 'worker_id')
      const engine_id = extractString(payload.params, 'worker_engine_id') || extractString(payload.params, 'engine_id')
      const model_id = extractString(payload.params, 'model_id')
      return worker_id && engine_id && model_id
        ? m.backend_error_worker_model_unavailable({ worker_id, engine_id, model_id }, options)
        : m.backend_error_worker_model_unavailable_generic({}, options)
    }
    case 'THINKING_MAP_NOT_SUPPORTED':
      return m.backend_error_thinking_map_not_supported({}, options)
    case 'WEB_SEARCH_ROUTE_UNAVAILABLE':
      return m.web_search_external_route_unavailable({}, options)
    case 'route_purpose_mismatch':
      return m.backend_error_request_route_purpose_mismatch({}, options)
    case 'route_purpose_unavailable':
      return m.backend_error_route_purpose_unavailable({}, options)
    case 'API_KEY_NAME_CONFLICT':
      return m.backend_error_api_key_name_conflict({ name }, options)
    case 'PROVIDER_IN_USE': {
      const routeCount = extractRouteCount(payload.params)
      return routeCount > 0
        ? m.backend_error_provider_in_use_routes({ count: routeCount }, options)
        : m.backend_error_provider_in_use_generic({}, options)
    }
    case 'ROUTE_PROTOCOL_MODEL_CONFLICT':
      return m.backend_error_protocol_model_conflict(
        { protocol: extractProtocol(payload.params) || 'openai', model: extractModel(payload.params) || '(unknown)' },
        options,
      )
    case 'THINKING_LEVEL_COVERAGE_REQUIRED':
      return m.backend_error_thinking_level_coverage(
        {
          provider_id: extractString(payload.params, 'provider_id'),
          model_id: extractString(payload.params, 'model_id'),
          level: extractString(payload.params, 'level'),
        },
        options,
      )
    case 'TARGET_GROUP_CONFIG_CONFLICT':
      return m.backend_error_target_group_config_conflict({}, options)
    case 'TARGET_GROUP_NOT_FOUND':
      return m.backend_error_target_group_not_found({}, options)
    case 'THINKING_CONTROL_UNREPRESENTABLE': {
      const levels = extractNamedStrings(payload.params, 'levels', 'level')
      const supported = extractStringArray(payload.params, 'supported_controls')
      return m.backend_error_thinking_control_unrepresentable(
        {
          provider_id: extractString(payload.params, 'provider_id'),
          model_id: extractString(payload.params, 'model_id'),
          levels: formatList(levels, locale),
          supported: formatList(
            (supported.length ? supported : ['effort', 'hidden']).map((kind) => thinkingControlKindLabel(kind, locale)),
            locale,
          ),
        },
        options,
      )
    }
    case 'CATALOG_REFRESH_FAILED':
      return m.backend_error_catalog_refresh_failed({}, options)
    case 'CATALOG_SCOPE_REFRESH_FAILED':
      return m.backend_error_catalog_scope_refresh_failed({}, options)
    case 'PROVIDER_ALLOWANCE_LOAD_FAILED':
      return m.backend_error_provider_allowance_load_failed({}, options)
    case 'PROVIDER_ALLOWANCE_REFRESH_FAILED':
      return m.backend_error_provider_allowance_refresh_failed({}, options)
    case 'PROVIDER_ALLOWANCE_UNAVAILABLE':
      return m.backend_error_provider_allowance_unavailable({}, options)
    case 'CATALOG_MODEL_NOT_FOUND':
      return m.backend_error_catalog_model_not_found({}, options)
    case 'CATALOG_PROVIDER_NOT_FOUND':
      return m.backend_error_catalog_provider_not_found({}, options)
    case 'CATALOG_CHANNEL_NOT_FOUND':
      return m.backend_error_catalog_channel_not_found({}, options)
    case 'CATALOG_FINGERPRINT_STALE':
      return m.backend_error_catalog_fingerprint_stale({}, options)
    case 'AUTH_ACCESS_DENIED':
      return m.backend_error_auth_access_denied({}, options)
    case 'AUTH_CALLBACK_URL_INVALID':
      return m.backend_error_auth_callback_url_invalid({}, options)
    case 'AUTH_CALLBACK_CODE_MISSING':
      return m.backend_error_auth_callback_code_missing({}, options)
    case 'AUTH_CALLBACK_STATE_MISSING':
    case 'AUTH_CALLBACK_STATE_MISMATCH':
      return m.backend_error_auth_callback_state_invalid({}, options)
    case 'AUTH_INVALID_GRANT':
      return m.backend_error_auth_invalid_grant({}, options)
    case 'AUTH_CONFIGURATION_ERROR':
      return m.backend_error_auth_configuration({}, options)
    case 'AUTH_TIMEOUT':
      return m.backend_error_auth_timeout({}, options)
    case 'AUTH_SESSION_REPLACED':
      return m.backend_error_auth_session_replaced({}, options)
    case 'AUTH_LISTENER_FATAL':
      return m.backend_error_auth_listener_fatal({}, options)
    case 'AUTH_SESSION_REQUIRED':
      return m.backend_error_auth_session_required({}, options)
    case 'AUTH_COMPLETION_IN_PROGRESS':
      return m.backend_error_auth_completion_in_progress({}, options)
    case 'AUTH_CODE_EXCHANGE_FAILED':
      return m.backend_error_auth_code_exchange_failed({}, options)
    case 'AUTH_PROFILE_FAILED':
      return m.backend_error_auth_profile_failed({}, options)
    case 'AUTH_PERMISSIONS_FAILED':
      return m.backend_error_auth_permissions_failed({}, options)
    case 'AUTH_IDENTITY_MISMATCH':
      return m.backend_error_auth_identity_mismatch({}, options)
    case 'AUTH_LICENSES_FAILED':
      return m.backend_error_auth_licenses_failed({}, options)
    case 'AUTH_LICENSE_SELECTION_REQUIRED':
      return m.backend_error_auth_license_selection_required({}, options)
    case 'AUTH_LICENSE_DENIED':
      return m.backend_error_auth_license_denied({}, options)
    case 'AUTH_LICENSE_SERVICE_DISABLED':
      return m.backend_error_auth_license_service_disabled({}, options)
    case 'AUTH_NO_LICENSE':
      return m.backend_error_auth_no_license({}, options)
    case 'AUTH_EXCHANGE_REJECTED':
      return m.backend_error_auth_exchange_rejected({}, options)
    case 'AUTH_EXCHANGE_RETRYABLE':
      return m.backend_error_auth_exchange_retryable({}, options)
    case 'AUTH_REFRESH_TOKEN_REQUIRED':
      return m.backend_error_auth_refresh_token_required({}, options)
    case 'AUTH_REFRESH_TOKEN_INVALID':
      return m.backend_error_auth_refresh_token_invalid({}, options)
    case 'AUTH_REFRESH_TOKEN_NOT_SUPPORTED':
      return m.backend_error_auth_refresh_token_not_supported({}, options)
    case 'media_generation_config_invalid':
      return m.media_generation_config_invalid({}, options)
    case 'media_generation_unavailable':
      return m.media_generation_unavailable({}, options)
    case 'media_generation_no_eligible_routes':
      return m.media_generation_no_eligible_routes({}, options)
    case 'media_generation_route_disabled':
      return m.media_generation_route_disabled({}, options)
    case 'media_generation_route_purpose_mismatch':
      return m.media_generation_route_purpose_mismatch({}, options)
    case 'media_generation_targets_missing':
      return m.media_generation_targets_missing({}, options)
    case 'media_generation_targets_purpose_mismatch':
      return m.media_generation_targets_purpose_mismatch({}, options)
    case 'media_generation_provider_missing':
      return m.media_generation_provider_missing({}, options)
    case 'media_generation_target_incompatible':
      return m.media_generation_target_incompatible({}, options)
    case 'MEDIA_UNDERSTANDING_STT_ROUTE_REQUIRED':
      return m.backend_error_media_understanding_stt_route_required({}, options)
    case 'MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE':
      return m.backend_error_media_understanding_stt_route_unavailable({}, options)
    case 'MEDIA_UNDERSTANDING_MODEL_REQUIRED':
      return m.backend_error_media_understanding_model_required({}, options)
    case 'MEDIA_UNDERSTANDING_MODEL_UNAVAILABLE':
      return m.backend_error_media_understanding_model_unavailable({}, options)
    case 'MEDIA_UNDERSTANDING_THINKING_LEVEL_REQUIRED':
      return m.backend_error_media_understanding_thinking_level_required({}, options)
    case 'MEDIA_UNDERSTANDING_THINKING_LEVEL_UNAVAILABLE':
      return m.backend_error_media_understanding_thinking_level_unavailable({}, options)
    case 'MEDIA_UNDERSTANDING_MODE_UNSUPPORTED':
      return m.backend_error_media_understanding_mode_unsupported({}, options)
    case 'MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE':
      return m.backend_error_media_understanding_config_unavailable({}, options)
    case 'CONFIG_CONFLICT':
      return m.market_error_version_conflict({}, options)
    case 'OPERATION_COMMITTED':
      return m.operation_committed({}, options)
    case 'platform_llm_not_configured':
      return m.platform_llm_error_not_configured({}, options)
    case 'platform_llm_route_invalid':
    case 'platform_llm_route_unavailable':
      return m.platform_llm_error_route_unavailable({}, options)
    case 'platform_llm_input_invalid':
      return m.platform_llm_error_input_invalid({}, options)
    case 'platform_llm_execution_failed':
      return m.platform_llm_error_execution_failed({}, options)
    case 'platform_error_not_found':
      return m.observation_platform_error_not_found({}, options)
    default:
      return null
  }
}

export function localizeBackendErrorMessage(error: unknown, locale: Locale = getLocale(), fallback?: string): string {
  return localizeKnownBackendError(error, locale) ?? fallback ?? m.observation_request_failed({}, { locale })
}

/** 技术详情也不展示 HTTP 响应正文或含敏感信息的诊断。 */
export function backendErrorDetail(error: unknown): string | undefined {
  if (error == null) return undefined
  const { raw, payload } = resolveErrorPayload(error)
  const code = typeof payload?.code === 'string' && /^[a-z0-9_.-]+$/i.test(payload.code) ? payload.code : undefined
  if (error instanceof Error && 'status' in error) {
    return code ?? (typeof error.status === 'number' ? `HTTP ${error.status}` : undefined)
  }
  const message = payload?.message ?? payload?.error ?? raw
  // 模块加载错误可能包含完整 URL，查询参数和片段不应进入页面。
  if (typeof message !== 'string' || /[?#]/.test(message) || !isSafeInferenceStreamMessage(message)) return code
  return [code, message === '[object Object]' ? undefined : message].filter(Boolean).join(': ')
}

export function localizePlatformActivityError(
  kind: 'web_search' | 'web_fetch',
  code: string,
  locale: Locale = getLocale(),
): string {
  const options = { locale }
  switch (code) {
    case 'timeout':
      return m.console_platform_activity_error_timeout({}, options)
    case 'too_many_requests':
    case 'rate_limited':
      return m.console_platform_activity_error_rate_limited({}, options)
    case 'unavailable':
    case 'upstream_error':
      return m.console_platform_activity_error_unavailable({}, options)
    case 'disabled':
      return m.console_platform_activity_error_disabled({}, options)
    case 'unsupported':
      return m.console_platform_activity_error_unsupported({}, options)
    case 'invalid_input':
    case 'invalid_tool_input':
    case 'invalid_arguments':
      return m.console_platform_activity_error_invalid_input({}, options)
    default:
      return kind === 'web_search'
        ? m.console_platform_activity_error_search_failed({}, options)
        : m.console_platform_activity_error_fetch_failed({}, options)
  }
}

function isSafeInferenceStreamMessage(message: string): boolean {
  const trimmed = message.trim()
  if (!trimmed || /^HTTP[ _]\d+$/.test(trimmed)) return false
  if (/^\s*</.test(trimmed) || /<(!doctype|html|head|body|script)\b/i.test(trimmed)) return false
  if (/\n\s+at\s+/.test(trimmed)) return false
  if (/(?:\b(?:authorization\s*:|bearer\s+\S+)|-----BEGIN [A-Z ]*PRIVATE KEY-----)/i.test(trimmed)) return false
  return true
}

export function localizeConsoleStreamError(
  error: { message?: string; code?: string; params?: Record<string, unknown>; source?: 'stream' } | null | undefined,
  locale: Locale = getLocale(),
): string {
  if (!error) return m.console_chat_request_failed({}, { locale })
  const known = localizeKnownBackendError(error, locale)
  if (known) return known
  if (error.source === 'stream' && typeof error.message === 'string' && isSafeInferenceStreamMessage(error.message)) {
    return error.message.trim()
  }
  return m.observation_request_failed({}, { locale })
}

export function redactionError(error: unknown, locale: Locale = getLocale()): string {
  const code = extractBackendErrorCode(error)
  if (
    code?.startsWith('credential_') ||
    code?.startsWith('custom_credential_') ||
    code === 'csrf_required' ||
    code === 'origin_mismatch' ||
    code === 'origin_required'
  )
    return localizeBackendErrorMessage({ code }, locale)
  return m.console_chat_request_failed({}, { locale })
}
