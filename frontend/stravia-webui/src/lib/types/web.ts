import type { ThinkingLevel } from './route'

export type WebProviderKind = string

export interface WebProviderCapabilities {
  search: boolean
  fetch: boolean
}

export interface WebProviderKindDescriptor {
  kind: WebProviderKind
  capabilities: WebProviderCapabilities
  requires_api_key: boolean
  singleton: boolean
  allow_delete: boolean
}

export interface WebProvider {
  id: string
  name: string
  kind: WebProviderKind
  api_key_configured: boolean
  proxy_mode: string
  config?: Record<string, unknown> | null
  capabilities: WebProviderCapabilities | null
  registered: boolean
  available: boolean
  unavailable_reason?: string | null
  allow_delete: boolean
  last_test_success?: boolean | null
  last_test_at?: string | null
  created_at: string
  updated_at: string
}

export interface CreateWebProvider {
  name: string
  kind: WebProviderKind
  api_key?: string | null
  proxy_mode?: string
  config?: Record<string, unknown> | null
}

export interface UpdateWebProvider {
  name?: string
  api_key?: string | null
  proxy_mode?: string
  config?: Record<string, unknown> | null
}

export interface WebAccessSettings {
  search_provider_ids: string[]
  fetch_provider_ids: string[]
  fetch_proxy_mode: string
}

export type WebSearchBackend = { kind: 'external'; route_id?: string | null }

export interface WebSearchConfig {
  revision: number
  enabled: boolean
  backend?: WebSearchBackend | null
  updated_at: string
}

export type UpdateWebSearchConfig = WebSearchConfig

export interface EligibleMediaModel {
  id: string
  model_id: string
  display_name: string
  supported_thinking_levels: ThinkingLevel[]
}

export interface ExternalSearchRoute {
  id: string
  model_id: string
  display_name: string
  available: boolean
}

export type MediaUnderstandingState = 'disabled' | 'unavailable' | 'available'

export type MediaUnderstandingKind = 'image' | 'audio'

export type AudioUnderstandingMode = 'native_inference' | 'stt_bridge'

export interface EligibleSttRoute {
  id: string
  model_id: string
  display_name: string
}

export interface MediaUnderstandingKindConfig {
  enabled: boolean
  model_id?: string | null
  thinking_level?: ThinkingLevel | null
  state: MediaUnderstandingState
  eligible_models: EligibleMediaModel[]
  /** Present on `audio`: `'native_inference'` (default) or `'stt_bridge'`. */
  mode?: AudioUnderstandingMode
  /** Present on `audio`: bound `audio_transcription` Route ID when using `stt_bridge`. */
  stt_route_id?: string | null
  default_language?: string | null
  default_prompt?: string | null
  max_audio_duration_sec?: number | null
  /** Present on `audio`: enabled `audio_transcription` Routes eligible for `stt_bridge`. */
  eligible_stt_routes?: EligibleSttRoute[]
  /** Present on `audio`: enabled text `inference` Routes eligible for `stt_bridge`. */
  eligible_text_models?: EligibleMediaModel[]
}

export type MediaUnderstandingConfigView = Record<
  MediaUnderstandingKind,
  MediaUnderstandingKindConfig & { revision: number }
>

export interface UpdateMediaUnderstandingConfig {
  enabled: boolean
  model_id?: string | null
  thinking_level?: ThinkingLevel | null
  mode?: AudioUnderstandingMode
  stt_route_id?: string | null
  default_language?: string | null
  default_prompt?: string | null
  max_audio_duration_sec?: number | null
}
