import type { CurrencyKind } from './money'
import type { PeakPricing, ProviderModelCost, ProviderModelModalities } from './provider'

export type RouteBilling =
  | { mode: 'per_call'; amount: string; currency: CurrencyKind }
  | { mode: 'per_image'; amount: string; currency: CurrencyKind; peak?: PeakPricing | null }
  | { mode: 'per_million_characters'; amount: string; currency: CurrencyKind; peak?: PeakPricing | null }
  | { mode: 'per_audio_minute'; amount: string; currency: CurrencyKind; peak?: PeakPricing | null }
  | { mode: 'per_token'; price: ProviderModelCost }

export interface Route {
  id: string
  purpose: RoutePurpose | null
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
  max_output_tokens?: number | null
  supports_image_input?: boolean
  supports_remote_compaction: boolean
  targets: Target[]
}

/** Allowlisted project directory entry: client identity, capabilities and user-facing prices only. */
export type ProjectModel = Pick<
  Route,
  | 'id'
  | 'model_id'
  | 'display_name'
  | 'is_enabled'
  | 'default_thinking_level'
  | 'supported_thinking_levels'
  | 'context_window'
  | 'max_output_tokens'
  | 'supports_image_input'
  | 'supports_remote_compaction'
> & {
  purpose: Exclude<RoutePurpose, 'web_search'>
  billing: RouteBilling | null
  modalities: ProviderModelModalities | null
}

export type RouteSelectionStrategy = 'traffic_equalization' | 'latency_preference'
export const routePurposes = [
  'inference',
  'image_generation',
  'web_search',
  'audio_speech',
  'audio_transcription',
  'embedding',
  'rerank',
] as const
export type RoutePurpose = (typeof routePurposes)[number]

export type TargetConfigMode = 'shared' | 'custom'

export type TargetBackendKind = 'provider' | 'worker'

interface TargetBase {
  id: string
  purpose_mismatch: boolean
  /** Purposes resolved by Core for this saved destination, regardless of availability. */
  route_purposes: RoutePurpose[]
  model_id: string
  model: string
  /** Provider Model / Worker Model 快照中的展示名；未登记时为 null，展示时回退到 `model`。 */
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

export interface ProviderTarget extends TargetBase {
  backend_kind: 'provider'
  provider_id: string
}

export interface WorkerTarget extends TargetBase {
  backend_kind: 'worker'
  worker_id: string
  engine_id: string
  max_queue_wait_ms?: number | null
}

export type Target = ProviderTarget | WorkerTarget

export type ThinkingLevel = 'off' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh' | 'max'

export type TargetThinkingControl = { type: 'effort'; value: string } | { type: 'hidden' }

export interface ThinkingLevelMapping {
  level: ThinkingLevel
  control: TargetThinkingControl
  source: 'generated' | 'overridden'
}

export interface CreateRoute {
  is_enabled?: boolean
  snapshots?: { provider_id: string; model: string }[]
  model_id: string
  purpose: RoutePurpose
  display_name?: string | null
  balance?: RouteSelectionStrategy
  targets: CreateTarget[]
  default_thinking_level?: ThinkingLevel | null
  billing?: RouteBilling | null
}

export type BindRouteInput =
  | {
      backend_kind: 'provider'
      route_id?: string
      purpose?: RoutePurpose
      provider_id: string
      model: string
      priority?: number
      first_token_timeout_ms?: number
      target_retry_budget?: number
      target_cooldown_ms?: number
    }
  | {
      backend_kind: 'worker'
      route_id?: string
      purpose?: RoutePurpose
      worker_id: string
      engine_id: string
      model: string
      priority?: number
      first_token_timeout_ms?: number
      target_retry_budget?: number
      target_cooldown_ms?: number
      max_queue_wait_ms?: number | null
    }

export type UnbindRouteInput =
  | { backend_kind: 'provider'; route_id: string; provider_id: string; model: string }
  | { backend_kind: 'worker'; route_id: string; worker_id: string; engine_id: string; model: string }

export interface UpdateRoute {
  snapshots?: { provider_id: string; model: string }[]
  model_id?: string
  purpose?: RoutePurpose
  display_name?: string | null
  balance?: RouteSelectionStrategy
  targets?: CreateTarget[]
  is_enabled?: boolean
  default_thinking_level?: ThinkingLevel | null
  billing?: RouteBilling | null
}

interface CreateTargetCommon {
  model: string
  enabled?: boolean
  priority?: number
  first_token_timeout_ms?: number
  target_retry_budget?: number
  target_cooldown_ms?: number
  config_mode?: TargetConfigMode
  thinking_level_map?: ThinkingLevelMapping[]
}

export interface CreateProviderTarget extends CreateTargetCommon {
  backend_kind: 'provider'
  provider_id: string
}

export interface CreateWorkerTarget extends CreateTargetCommon {
  backend_kind: 'worker'
  worker_id: string
  engine_id: string
  max_queue_wait_ms?: number | null
}

export type CreateTarget = CreateProviderTarget | CreateWorkerTarget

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

export interface ProviderTargetRuntimeStatus {
  target_id: string
  backend_kind: 'provider'
  provider_id: string
  model: string
  state: TargetRuntimeState
  /** Owning Provider is administratively disabled (`is_enabled = false`). */
  provider_disabled?: boolean
  /** ADR-0073: the owning Provider's credentials were rejected upstream. */
  credential_invalid?: boolean
  allowance_suspended?: boolean
  cooldown_remaining_ms: number | null
}

export interface WorkerTargetRuntimeStatus {
  target_id: string
  backend_kind: 'worker'
  worker_id: string
  engine_id: string
  model: string
  state: TargetRuntimeState
  worker_online: boolean
  model_ready: boolean
  active_queue_depth: number
  cooldown_remaining_ms: number | null
}

export type TargetRuntimeStatus = ProviderTargetRuntimeStatus | WorkerTargetRuntimeStatus
