import type { ApiKeySpend } from './money'
import type { MediaGenerationCapabilityConfig, MediaGenerationValidation } from './media-generation'
import type { ThinkingLevel } from './route'
import type {
  AudioUnderstandingMode,
  MediaUnderstandingKindConfig,
  WebSearchBackend,
  WebSearchConfig,
} from './web'

export const DEFAULT_PROJECT_ID = 'default'

export type FeatureOverrideMode = 'inherit' | 'override'

export type FeatureOverride<T> = { mode: 'inherit' } | { mode: 'override'; config: T }

export interface WebSearchOverride {
  enabled: boolean
  backend?: WebSearchBackend | null
}

export interface ImageUnderstandingOverride {
  enabled: boolean
  model_id?: string | null
  thinking_level?: ThinkingLevel | null
}

export interface AudioUnderstandingOverride {
  enabled: boolean
  model_id?: string | null
  thinking_level?: ThinkingLevel | null
  mode: AudioUnderstandingMode
  stt_route_id?: string | null
  default_language?: string | null
  default_prompt?: string | null
  max_audio_duration_sec?: number | null
}

export interface EffectiveWebSearchView {
  mode: FeatureOverrideMode
  override: FeatureOverride<WebSearchOverride>
  effective: WebSearchConfig
  global_enabled?: boolean
}

export interface EffectiveMediaUnderstandingImageView {
  mode: FeatureOverrideMode
  override: FeatureOverride<ImageUnderstandingOverride>
  effective: MediaUnderstandingKindConfig
  global_enabled?: boolean
}

export interface EffectiveMediaUnderstandingAudioView {
  mode: FeatureOverrideMode
  override: FeatureOverride<AudioUnderstandingOverride>
  effective: MediaUnderstandingKindConfig
  global_enabled?: boolean
}

export interface EffectiveMediaGenerationCapabilityView {
  mode: FeatureOverrideMode
  override: FeatureOverride<MediaGenerationCapabilityConfig>
  effective: MediaGenerationCapabilityConfig
  validation: MediaGenerationValidation
  global_enabled?: boolean
}

export interface HistoryRecallConfig {
  enabled: boolean
}

export interface HistoryRecallProjectOverride {
  enabled: boolean
}

export interface EffectiveHistoryRecallView {
  mode: FeatureOverrideMode
  override: FeatureOverride<HistoryRecallProjectOverride>
  effective: HistoryRecallConfig
  global_enabled?: boolean
}

export interface ReversibleRedactionProjectOverride {
  enabled: boolean
  disabled_builtin_rules: string[]
  global_custom_rule_overrides: Record<string, boolean>
}

export interface EffectiveReversibleRedactionConfig {
  enabled: boolean
  disabled_builtin_rules: string[]
  global_custom_rule_overrides: Record<string, boolean>
}

export interface EffectiveReversibleRedactionView {
  mode: FeatureOverrideMode
  override: FeatureOverride<ReversibleRedactionProjectOverride>
  effective: EffectiveReversibleRedactionConfig
  global_enabled?: boolean
}

export interface EffectiveProjectConfigView {
  project_id: string
  web_search: EffectiveWebSearchView
  media_understanding: {
    image: EffectiveMediaUnderstandingImageView
    audio: EffectiveMediaUnderstandingAudioView
  }
  media_generation: {
    image: EffectiveMediaGenerationCapabilityView
    speech: EffectiveMediaGenerationCapabilityView
  }
  history_recall: EffectiveHistoryRecallView
  reversible_redaction: EffectiveReversibleRedactionView
}

export interface Project {
  id: string
  name: string
  description: string
  is_default: boolean
  is_enabled: boolean
  expires_at?: string | null
  rpm_limit: number | null
  /** Decimal string in the current display currency; null means unlimited. */
  spend_limit?: string | null
  spend?: ApiKeySpend
  /** Remaining available spend in display currency; null means unlimited. */
  spend_available?: string | null
  allow_all_models: boolean
  model_ids: string[]
  feature_overrides: Record<string, unknown>
  api_key_count: number
  created_at: string
  updated_at: string
}

export interface CreateProject {
  name: string
  description?: string
  is_enabled?: boolean
  expires_at?: string
  rpm_limit?: number | null
  spend_limit?: string | null
  allow_all_models?: boolean
  model_ids?: string[]
}

export interface UpdateProject {
  name?: string
  description?: string
  is_enabled?: boolean
  expires_at?: string | null
  rpm_limit?: number | null
  spend_limit?: string | null
  allow_all_models?: boolean
  model_ids?: string[]
}
