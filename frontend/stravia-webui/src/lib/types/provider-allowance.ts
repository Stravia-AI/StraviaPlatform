export type ProviderAllowanceStatus = 'fresh' | 'stale' | 'error'
export type AllowanceKind = 'quota_window' | 'request_allowance' | 'balance'
export type AllowanceCondition = 'normal' | 'tight' | 'exhausted'
export type ExhaustionForecastStatus = 'no_risk' | 'will_exhaust' | 'unknown'
/** Host-classified diagnostics. A denied check is not evidence of an invalid credential. */
export type ProviderAllowanceErrorCategory =
  | 'visibility_disabled'
  | 'no_data'
  | 'permission_denied'
  | 'authentication'
  | 'verification_required'
  | 'rate_limited'
  | 'timeout'
  | 'upstream_unavailable'
  | 'invalid_response'

export type ProviderAllowanceVerificationKind = 'verify' | 'appeal'

export interface ProviderAllowanceVerification {
  kind: ProviderAllowanceVerificationKind
  url?: string
  learn_more_url?: string
}

export type ProviderAllowanceBillingKind = 'usage' | 'subscription'

/** 供应商插件识别出的计费方式，只是成本方式的建议；价格是一个周期的官方标价，币种为 ISO 4217 代码。 */
export interface ProviderAllowanceBilling {
  kind: ProviderAllowanceBillingKind
  period?: 'month' | 'year'
  price?: { amount: string; currency: string }
}

export interface AllowanceAmount {
  value: number
  unit: string
  currency?: string
}

export interface Allowance {
  key: string
  guarded: boolean
  label: string
  kind: AllowanceKind
  used?: AllowanceAmount
  remaining?: AllowanceAmount
  limit?: AllowanceAmount
  used_percent?: number
  window_seconds?: number
  upstream_allowed?: boolean
  blocked_by?: string
  reset_at?: number
  condition?: AllowanceCondition
  forecast: { status: ExhaustionForecastStatus; projected_remaining_percent?: number; exhausts_at?: number }
}

export interface ModelAllowance {
  model: string
  allowances: Allowance[]
}

export interface ProviderAllowanceError {
  category: ProviderAllowanceErrorCategory
  message: string
  verification?: ProviderAllowanceVerification
}

export type AccountHoldReason = 'verification_required' | 'appeal_required' | 'account_suspended'

export interface ProviderAccountHold {
  reason: AccountHoldReason
  source_operation?: string
  account_label?: string
  action_url?: string
  learn_more_url?: string
  held_at: string
  updated_at: string
}

/** Safe probe links; only an active appeal can supply missing fields from storage. */
export type ProviderAccountHoldLinks = Pick<ProviderAccountHold, 'action_url' | 'learn_more_url'>

export type ProviderAccountHoldResumeStatus = 'resumed' | 'still_held' | 'not_held'

export interface ProviderAccountHoldResumeResult {
  provider_id: string
  status: ProviderAccountHoldResumeStatus
  forced: boolean
  probe?: string
  account_hold?: ProviderAccountHold | null
  message?: string
}

export interface ProviderAllowanceTarget {
  provider_id: string
  guard_supported: boolean
  suspension: AllowanceSuspension | null
  account_hold?: ProviderAccountHold | null
  provider_name: string
  catalog_provider_id: string
  channel: string
  snapshot?: ProviderAllowanceSnapshot
  refreshing: boolean
}

export interface ProviderAllowanceGuardUpdate {
  keys: string[]
  target: ProviderAllowanceTarget
}

export type ProviderAllowanceResetUnavailableReason =
  'expired' | 'not_started' | 'paused' | 'not_limited' | 'cooldown' | 'ineligible' | 'exhausted' | 'unavailable'

export type ProviderAllowanceResetOutcome =
  'reset' | 'already_used' | 'not_limited' | 'cooldown' | 'ineligible' | 'unavailable'

export interface ProviderAllowanceResetGrant {
  id: string
  label: string
  remaining: number
  expires_at?: number | null
  usable: boolean
  unavailable_reason?: ProviderAllowanceResetUnavailableReason | null
}

export interface ProviderAllowanceResets {
  remaining: number
  grants: ProviderAllowanceResetGrant[]
}

export interface ProviderAllowanceResetRequest {
  grant_id: string
  request_id: string
  retry?: boolean
}

export interface ProviderAllowanceResetResult {
  outcome: ProviderAllowanceResetOutcome
}

export interface ProviderAllowanceSnapshot {
  provider_id: string
  guard_supported: boolean
  missing_guarded_keys: string[]
  suspension: AllowanceSuspension | null
  account_hold?: ProviderAccountHold | null
  provider_name: string
  catalog_provider_id: string
  channel: string
  plan_label?: string
  account_label?: string
  billing?: ProviderAllowanceBilling
  resets?: ProviderAllowanceResets | null
  status: ProviderAllowanceStatus
  allowances: Allowance[]
  models: ModelAllowance[]
  fetched_at?: string
  error?: ProviderAllowanceError
}

export interface AllowanceSuspension {
  suspended_at: string
  triggered_keys: string[]
  earliest_reset_at: number | null
}
