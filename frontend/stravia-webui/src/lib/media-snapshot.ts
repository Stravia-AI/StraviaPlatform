import type {
  MediaGenerationConfigView,
  MediaUnderstandingConfigView,
  PlatformLlmConfigView,
  EligibleMediaGenerationRoute,
  PlatformLlmRouteSummary,
  ConversationTitleResult,
  GenerateProviderConfigGroupResult,
} from './types.js'
import type { ConnectClientApplyPlan } from './connect-client-apply.js'
import type { OmpOptions } from './connect.js'

function check(ok: unknown): asserts ok {
  if (!ok) throw new SyntaxError('Invalid management snapshot')
}
const id = (value: unknown): value is string => typeof value === 'string' && !!value && value.trim() === value
const nullable = (value: unknown) => value === null || typeof value === 'string'
const level = (value: string) => ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'].includes(value)
export function unwrap<T>(value: { data: T }): T {
  check(
    value &&
      typeof value === 'object' &&
      !Array.isArray(value) &&
      !('commit_state' in value) &&
      !('TaskError' in value) &&
      !('task_error' in value) &&
      (!('error' in value) || value.error === null) &&
      value.data != null &&
      (typeof value.data !== 'object' ||
        ((!('error' in value.data) || value.data.error === null) &&
          !('TaskError' in value.data) &&
          !('task_error' in value.data) &&
          !('commit_state' in value.data))),
  )
  return value.data
}
function unique<T>(rows: T[], key: (row: T) => string) {
  check(Array.isArray(rows))
  const seen = new Set<string>()
  for (const row of rows) {
    check(row)
    const name = key(row)
    check(id(name) && !seen.has(name))
    seen.add(name)
  }
}
function routes(rows: PlatformLlmRouteSummary[]) {
  unique(rows, (row) => row.id)
  unique(rows, (row) => row.model_id)
  check(rows.every((row) => typeof row.display_name === 'string'))
}
export function generationRoutes(rows: EligibleMediaGenerationRoute[]) {
  unique(rows, (row) => row.id)
  check(rows.every((row) => nullable(row.name)))
  return rows
}
export function generation(value: MediaGenerationConfigView) {
  check(Number.isSafeInteger(value.revision) && value.revision >= 0)
  for (const kind of ['image', 'speech'] as const) {
    const result = value.validation?.[kind]
    check(
      typeof value.config?.[kind]?.enabled === 'boolean' &&
        typeof result?.valid === 'boolean' &&
        nullable(result.code) &&
        nullable(result.message),
    )
  }
  return value
}
export function understanding(value: MediaUnderstandingConfigView) {
  check(
    value.audio?.mode &&
      Array.isArray(value.audio.eligible_stt_routes) &&
      Array.isArray(value.audio.eligible_text_models),
  )
  for (const card of [value.image, value.audio]) {
    check(
      Number.isSafeInteger(card?.revision) &&
        card.revision >= 0 &&
        typeof card?.enabled === 'boolean' &&
        ['available', 'disabled', 'unavailable'].includes(card.state) &&
        (card.model_id === null || id(card.model_id)) &&
        (card.thinking_level === null || (card.thinking_level && level(card.thinking_level))),
    )
    for (const list of [
      card.eligible_models,
      ...(card.eligible_text_models === undefined ? [] : [card.eligible_text_models]),
    ]) {
      routes(list)
      for (const row of list) {
        unique(row.supported_thinking_levels, (v) => v)
        check(row.supported_thinking_levels.every(level))
      }
    }
    if (card.eligible_stt_routes !== undefined) routes(card.eligible_stt_routes)
    if (card.mode !== undefined) check(['native_inference', 'stt_bridge'].includes(card.mode))
    for (const text of [card.default_language, card.default_prompt, card.stt_route_id])
      check(text === undefined || nullable(text))
    if (card.max_audio_duration_sec != null)
      check(Number.isSafeInteger(card.max_audio_duration_sec) && card.max_audio_duration_sec > 0)
  }
  return value
}
export function taskModel(value: PlatformLlmConfigView) {
  check(Number.isSafeInteger(value.revision) && value.revision >= 0)
  routes(value.eligible_routes)
  if (value.status === 'available') {
    check(value.route && value.route.id === value.route_id)
    routes([value.route])
    check(value.eligible_routes.some((row) => row.id === value.route_id && row.model_id === value.route?.model_id))
  } else
    check(
      value.route === null &&
        (value.status === 'unset' ? value.route_id === null : value.status === 'unavailable' && id(value.route_id)),
    )
  return value
}
export function title(value: ConversationTitleResult) {
  check(nullable(value.title))
  return value
}
export function group(value: GenerateProviderConfigGroupResult) {
  check(
    value.values &&
      typeof value.values === 'object' &&
      !Array.isArray(value.values) &&
      Object.keys(value.values).length &&
      (value.fallback_applied === undefined || typeof value.fallback_applied === 'boolean'),
  )
  return value
}
export function options(value: OmpOptions) {
  unique(value.models, (row) => row.modelId)
  check(
    value.models.every((row) => typeof row.displayName === 'string') &&
      Number.isSafeInteger(value.imageModelCount) &&
      value.imageModelCount >= 0 &&
      ['available', 'disabled', 'no_models'].includes(value.imageGeneration) &&
      ['available', 'disabled', 'unbound'].includes(value.webSearch),
  )
  return value
}
export function plan(value: ConnectClientApplyPlan) {
  check(typeof value.preview === 'string' && Array.isArray(value.paths) && value.paths.every(id))
  if (value.downloads !== undefined) {
    unique(value.downloads, (file) => file.path)
    check(value.downloads.every((file) => typeof file.content === 'string'))
  }
  return value
}
