import type { WebAccessSettings, WebSearchConfig, ExternalSearchRoute, EffectiveProjectConfigView } from './types.js'

function check(condition: boolean) {
  if (!condition) throw new Error('Incomplete web settings snapshot')
}
function id(value: string) {
  return typeof value === 'string' && value.trim() !== '' && value === value.trim()
}
function ids(list: string[]) {
  return Array.isArray(list) && list.every(id) && new Set(list).size === list.length
}
export function accessSnapshot(value: WebAccessSettings) {
  check(!!value && ids(value.fetch_provider_ids) && ids(value.search_provider_ids) && id(value.fetch_proxy_mode))
  return value
}
export function searchSnapshot(value: WebSearchConfig) {
  check(
    !!value &&
      Number.isSafeInteger(value.revision) &&
      value.revision >= 0 &&
      typeof value.updated_at === 'string' &&
      typeof value.enabled === 'boolean',
  )
  const binding = value.backend
  check(
    binding === null ||
      (!!binding &&
        binding.kind === 'external' &&
        (binding.route_id === null || (typeof binding.route_id === 'string' && id(binding.route_id)))),
  )
  check(!value.enabled || !!binding?.route_id)
  return value
}
export function routeSnapshot(value: ExternalSearchRoute[]) {
  check(
    Array.isArray(value) &&
      value.every(
        (route) =>
          !!route &&
          id(route.id) &&
          id(route.model_id) &&
          typeof route.display_name === 'string' &&
          typeof route.available === 'boolean',
      ) &&
      ids(value.map((route) => route.id)) &&
      ids(value.map((route) => route.model_id)),
  )
  return value
}
export function projectWebSnapshot(value: EffectiveProjectConfigView, projectId: string) {
  check(!!value && value.project_id === projectId)
  for (const card of [
    value.web_search,
    value.web_fetch,
    value.media_understanding?.image,
    value.media_understanding?.audio,
    value.media_generation?.image,
    value.media_generation?.speech,
    value.reversible_redaction,
  ]) {
    check(
      !!card &&
        typeof card.effective?.enabled === 'boolean' &&
        (card.mode === 'inherit' || card.mode === 'override') &&
        card.override?.mode === card.mode &&
        (card.override.mode === 'inherit' || typeof card.override.config?.enabled === 'boolean'),
    )
  }
  const {
    web_search: search,
    web_fetch: fetch,
    media_understanding: understanding,
    media_generation: generation,
    reversible_redaction: protection,
  } = value
  searchSnapshot(search.effective)
  check(
    fetch.effective.enabled ===
      (fetch.override.mode === 'override' ? fetch.override.config.enabled : search.effective.enabled),
  )
  for (const card of [
    search,
    understanding.image,
    understanding.audio,
    generation.image,
    generation.speech,
    protection,
  ])
    check(typeof card.global_enabled === 'boolean')
  if (search.override.mode === 'override') {
    const { backend, enabled } = search.override.config
    check(
      backend === null ||
        (!!backend &&
          backend.kind === 'external' &&
          (backend.route_id === null || (typeof backend.route_id === 'string' && id(backend.route_id)))),
    )
    check(enabled === search.effective.enabled && backend?.route_id === search.effective.backend?.route_id)
  }
  const nullable = (value: unknown) => value === null || typeof value === 'string'
  const level = (value: string) => ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'].includes(value)
  const audio = understanding.audio.effective
  check(
    (audio.mode === 'native_inference' || audio.mode === 'stt_bridge') &&
      Array.isArray(audio.eligible_text_models) &&
      Array.isArray(audio.eligible_stt_routes) &&
      [audio.default_prompt, audio.stt_route_id, audio.default_language].every(
        (text) => text === undefined || nullable(text),
      ) &&
      (audio.max_audio_duration_sec == null ||
        (Number.isSafeInteger(audio.max_audio_duration_sec) &&
          audio.max_audio_duration_sec >= 0 &&
          audio.max_audio_duration_sec <= 4294967295)),
  )
  function validModels(models: typeof understanding.audio.effective.eligible_models) {
    if (!Array.isArray(models) || !ids(models.map((row) => row?.id)) || !ids(models.map((row) => row?.model_id)))
      return false
    return models.every(
      (model) =>
        !!model &&
        id(model.id) &&
        id(model.model_id) &&
        typeof model.display_name === 'string' &&
        Array.isArray(model.supported_thinking_levels) &&
        ids(model.supported_thinking_levels) &&
        model.supported_thinking_levels.every(level),
    )
  }
  for (const { effective } of [understanding.image, understanding.audio]) {
    check(
      nullable(effective.model_id) &&
        (effective.thinking_level === null || (!!effective.thinking_level && level(effective.thinking_level))) &&
        ['available', 'unavailable', 'disabled'].includes(effective.state) &&
        validModels(effective.eligible_models) &&
        (effective.eligible_stt_routes === undefined ||
          (Array.isArray(effective.eligible_stt_routes) &&
            ids(effective.eligible_stt_routes.map((row) => row?.id)) &&
            ids(effective.eligible_stt_routes.map((row) => row?.model_id)) &&
            effective.eligible_stt_routes.every((row) => typeof row.display_name === 'string'))) &&
        (effective.eligible_text_models === undefined || validModels(effective.eligible_text_models)),
    )
  }
  for (const { validation } of [generation.image, generation.speech])
    check(
      !!validation &&
        typeof validation.valid === 'boolean' &&
        nullable(validation.message) &&
        nullable(validation.code),
    )
  const rules = protection.effective.global_custom_rule_overrides
  check(
    ids(protection.effective.disabled_builtin_rules) &&
      !!rules &&
      typeof rules === 'object' &&
      !Array.isArray(rules) &&
      Object.values(rules).every((flag) => typeof flag === 'boolean'),
  )
  return value
}
