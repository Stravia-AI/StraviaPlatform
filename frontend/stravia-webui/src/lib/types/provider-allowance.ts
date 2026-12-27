import type * as Admin from '#lib/generated/admin/types.gen.js'

export type {
  ProviderAllowanceStatus,
  AllowanceKind,
  AllowanceCondition,
  ExhaustionForecastStatus,
  /** Host-classified diagnostics. A denied check is not evidence of an invalid credential. */
  ProviderAllowanceErrorCategory,
  ProviderAllowanceVerificationKind,
  ProviderAllowanceVerification,
  ProviderAllowanceBillingKind,
  /** 供应商插件识别出的计费方式，只是成本方式的建议；价格是一个周期的官方标价，币种为 ISO 4217 代码。 */
  ProviderAllowanceBilling,
  AllowanceAmount,
  Allowance,
  ModelAllowance,
  ProviderAllowanceError,
  /** Safe probe links; only an active appeal can supply missing fields from storage. */
  ProviderAccountHoldLinks,
  ProviderAccountHoldResumeStatus,
  ProviderAllowanceResetUnavailableReason,
  ProviderAllowanceResetOutcome,
  ProviderAllowanceResetResult,
} from '#lib/generated/admin/types.gen.js'

export type AccountHoldReason = 'verification_required' | 'appeal_required' | 'account_suspended'

export interface ProviderAccountHold extends Omit<Admin.ProviderAccountHold, 'reason'> {
  reason: AccountHoldReason
}

export interface ProviderAccountHoldResumeResult extends Omit<Admin.ProviderAccountHoldResumeResult, 'account_hold'> {
  account_hold?: ProviderAccountHold | null
}

export interface ProviderAllowanceTarget extends Omit<
  Admin.ProviderAllowanceTarget,
  'suspension' | 'account_hold' | 'snapshot'
> {
  suspension: AllowanceSuspension | null
  account_hold?: ProviderAccountHold | null
  snapshot?: ProviderAllowanceSnapshot
}

export interface ProviderAllowanceGuardUpdate {
  keys: string[]
  target: ProviderAllowanceTarget
}

export interface ProviderAllowanceResetGrant extends Omit<Admin.ProviderAllowanceResetGrant, 'label'> {
  label: string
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

export interface ProviderAllowanceSnapshot extends Omit<
  Admin.ProviderAllowanceSnapshot,
  'suspension' | 'account_hold' | 'resets'
> {
  suspension: AllowanceSuspension | null
  account_hold?: ProviderAccountHold | null
  resets?: ProviderAllowanceResets | null
}

export interface AllowanceSuspension {
  suspended_at: string
  triggered_keys: string[]
  earliest_reset_at: number | null
}
