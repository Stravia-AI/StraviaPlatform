import type { CurrencyKind } from './money'
import type { ProviderModelCost } from './provider'

export type RouteBilling =
  { mode: 'per_call'; amount: string; currency: CurrencyKind } | { mode: 'per_token'; price: ProviderModelCost }

export interface Route {
  id: string
  purpose: RoutePurpose | null
  image_generation_bound: boolean
  speech_generation_bound?: boolean
  model_id: string
  web_search_bound: boolean
  display_name?: string | null
  balance: RouteSelectionStrategy
  target_provider: string
  target_model: string | null
  is_enabled: boolean
  billing?: RouteBilling | null
  created_at: string
  default_thinking_level?: ThinkingLevel | null
  supported_thinking_levels: ThinkingLevel[]
  context_window?: number | null
  supports_image_input?: boolean
  supports_remote_compaction: boolean
  targets: Target[]
}

export type RouteSelectionStrategy = 'traffic_equalization' | 'latency_preference'
export const routePurposes = ['inference', 'image_generation', 'web_search'] as const
export type RoutePurpose = (typeof routePurposes)[number]

export type TargetConfigMode = 'shared' | 'custom'

export interface Target {
  id: string
  purpose_mismatch: boolean
  /** Purposes resolved by Core for this saved destination, regardless of availability. */
  route_purposes: RoutePurpose[]
  model_id: string
  provider_id: string
  model: string
  /** Provider Model 快照中的展示名；未登记时为 null，展示时回退到 `model`。 */
  model_name?: string | null
  enabled: boolean
  priority: number
  first_token_timeout_ms: number
  target_retry_budget: number
  target_cooldown_ms: number
  config_mode?: TargetConfigMode
  created_at: string
  thinking_level_map: ThinkingLevelMapping[]
}

export type ThinkingLevel = 'off' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max'

export type TargetThinkingControl = { type: 'effort'; value: string } | { type: 'hidden' }

export interface ThinkingLevelMapping {
  level: ThinkingLevel
  control: TargetThinkingControl
  source: 'generated' | 'overridden'
}

export interface CreateRoute {
  model_id: string
  purpose: RoutePurpose
  display_name?: string | null
  balance?: RouteSelectionStrategy
  targets: CreateTarget[]
  default_thinking_level?: ThinkingLevel | null
  billing?: RouteBilling | null
}

export interface BindRouteInput {
  route_id?: string
  provider_id: string
  provider_model_id: string
  priority?: number
  first_token_timeout_ms?: number
  target_retry_budget?: number
  target_cooldown_ms?: number
}

export interface UnbindRouteInput {
  route_id: string
  provider_id: string
  provider_model_id: string
}

export interface UpdateRoute {
  model_id?: string
  purpose?: RoutePurpose
  display_name?: string | null
  balance?: RouteSelectionStrategy
  targets?: CreateTarget[]
  is_enabled?: boolean
  default_thinking_level?: ThinkingLevel | null
  billing?: RouteBilling | null
}

export interface CreateTarget {
  provider_id: string
  model: string
  enabled?: boolean
  priority?: number
  first_token_timeout_ms?: number
  target_retry_budget?: number
  target_cooldown_ms?: number
  config_mode?: TargetConfigMode
  thinking_level_map?: ThinkingLevelMapping[]
}

export interface TargetGroupThinkingResetInput {
  enabled: boolean
  priority: number
  model: string
  provider_type?: string
  level: ThinkingLevel
  include_custom?: boolean
}

export interface TargetGroupThinkingRegenerateInput {
  enabled: boolean
  priority: number
  model: string
  provider_type?: string
  include_custom?: boolean
}

export type TargetRuntimeState = 'available' | 'cooling_down' | 'half_open' | 'probing'

export interface TargetRuntimeStatus {
  target_id: string
  provider_id: string
  model: string
  state: TargetRuntimeState
  /** ADR-0073: the owning Provider's credentials were rejected upstream. */
  credential_invalid?: boolean
  allowance_suspended?: boolean
  cooldown_remaining_ms: number | null
}
