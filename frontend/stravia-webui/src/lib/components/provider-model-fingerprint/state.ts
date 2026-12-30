import { parseAbsolute } from '@internationalized/date'
import { formatLogTime } from '#lib/format.js'
import type { Locale } from '#lib/paraglide/runtime.js'
import type {
  FingerprintDetail,
  FingerprintStatusProjection,
  FingerprintTargetUpdate,
  FingerprintState,
  FingerprintInconclusiveReason,
} from '#lib/generated/admin/types.gen.js'
import * as m from '#lib/paraglide/messages.js'

export const states = {
  untested: m.fp_untested,
  matched: m.fp_matched,
  mismatch: m.fp_mismatch,
  checking: m.fp_checking,
  unmatched: m.fp_unmatched,
  inconclusive: m.fp_inconclusive,
} satisfies Record<FingerprintState, () => string>
export const reasons = {
  bank_unavailable: m.fp_bank_unavailable,
  target_unmatched: m.fp_target_unmatched,
  cancelled: m.fp_cancelled,
  timeout: m.fp_timeout,
  upstream_error: m.fp_upstream_error,
  stream_interrupted: m.fp_stream_interrupted,
  truncated: m.fp_truncated,
  unscorable: m.fp_unscorable,
  uncalibrated: m.fp_uncalibrated,
} satisfies Record<FingerprintInconclusiveReason, () => string>

export function stateOf(status?: FingerprintStatusProjection): FingerprintState {
  return status?.active_probe ? 'checking' : (status?.state ?? 'untested')
}

export function automaticLabel(status: FingerprintStatusProjection) {
  return [m.fp_auto(), status.automatic_target_id || m.fp_unmatched()].join(' · ')
}

export function bankVersionLabel(version: string | null | undefined, locale: Locale) {
  if (!version) return '—'
  try {
    return formatLogTime(parseAbsolute(version, 'UTC').toDate(), locale)
  } catch {
    return version
  }
}

export function bankVersionTitle(version?: string | null, sha256?: string | null) {
  return [version, sha256?.slice(0, 10)].filter(Boolean).join(' ') || undefined
}

export function canRefreshBank(bank: { isFetching: boolean; isError: boolean; data?: { read_only: boolean } }) {
  return !bank.isFetching && !bank.isError && bank.data?.read_only === false
}

export function actionError(error: unknown, refreshingBank = false) {
  const code = error && typeof error === 'object' && 'code' in error ? error.code : undefined
  if (code === 'fingerprint_probe_in_progress') return refreshingBank ? m.fp_bank_busy() : m.fp_progress()
  if (code === 'fingerprint_model_ineligible') return m.fp_ineligible()
  if (code === 'invalid_fingerprint_target') return m.fp_invalid()
  if (code === 'fingerprint_revision_conflict') return m.fp_conflict()
  if (code === 'fingerprint_bank_unavailable') return m.fp_bank_unavailable()
  if (code === 'invalid_fingerprint_policy') return m.fp_invalid_policy()
}

// 编辑中的 revision 属于开始编辑时的快照，不能被后台读取的新版本覆盖。
export function targetForm(detail: FingerprintDetail, draft?: FingerprintTargetUpdate): FingerprintTargetUpdate {
  if (draft?.model_id === detail.model_id) return draft
  const { model_id, revision, target_mode, manual_target_id, top_k, min_confidence, reasoning_effort } = detail
  return {
    model_id,
    revision,
    target_mode,
    manual_target_id: manual_target_id ?? null,
    top_k,
    min_confidence,
    reasoning_effort,
  }
}

export function dirty(detail: FingerprintDetail, value: FingerprintTargetUpdate) {
  const source = targetForm(detail)
  return (
    source.target_mode !== value.target_mode ||
    source.manual_target_id !== value.manual_target_id ||
    source.top_k !== value.top_k ||
    source.min_confidence !== value.min_confidence ||
    source.reasoning_effort !== value.reasoning_effort
  )
}

export function valid(value: FingerprintTargetUpdate) {
  return (
    Number.isInteger(value.top_k) &&
    value.top_k >= 1 &&
    value.top_k <= 5 &&
    Number.isFinite(value.min_confidence) &&
    value.min_confidence >= 0 &&
    value.min_confidence <= 1
  )
}
