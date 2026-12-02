import * as m from '#lib/paraglide/messages.js'
import {
  buildModelCostJson,
  emptyPriceForm,
  peakFormJson,
  peakFromCost,
  priceFormFromCost,
  validatePeakForm,
  type PeakForm,
  type PriceForm,
} from '#lib/components/price-form.js'
import type { CurrencyKind, RouteBilling, RoutePurpose } from '#lib/types.js'

export type RouteBillingMode =
  | 'none'
  | 'per_call'
  | 'per_token'
  | 'per_image'
  | 'per_million_characters'
  | 'per_audio_minute'

export type UnitBillingMode = Exclude<RouteBillingMode, 'none' | 'per_token'>
export type PeakUnitBillingMode = Exclude<UnitBillingMode, 'per_call'>

export interface RouteBillingDraft {
  mode: RouteBillingMode
  amount: string
  currency: CurrencyKind
  peak: PeakForm | null
  price: PriceForm
}

const nonNegativeDecimalPattern = /^(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$/

export function isUnitBillingMode(mode: RouteBillingMode): mode is UnitBillingMode {
  return (
    mode === 'per_call' || mode === 'per_image' || mode === 'per_million_characters' || mode === 'per_audio_minute'
  )
}

export function supportsUnitPeakPricing(mode: RouteBillingMode): mode is PeakUnitBillingMode {
  return mode === 'per_image' || mode === 'per_million_characters' || mode === 'per_audio_minute'
}

/**
 * Returns all 6 billing modes ordered with the purpose-appropriate primary mode first
 * after `none`, while keeping every backend-supported billing mode accessible.
 */
export function orderedBillingModesForPurpose(purpose: RoutePurpose | null): readonly RouteBillingMode[] {
  switch (purpose) {
    case 'image_generation':
      return ['none', 'per_image', 'per_call', 'per_token', 'per_million_characters', 'per_audio_minute']
    case 'audio_speech':
      return ['none', 'per_million_characters', 'per_call', 'per_token', 'per_audio_minute', 'per_image']
    case 'audio_transcription':
      return ['none', 'per_audio_minute', 'per_call', 'per_token', 'per_million_characters', 'per_image']
    case 'web_search':
      return ['none', 'per_call', 'per_token', 'per_image', 'per_million_characters', 'per_audio_minute']
    case 'inference':
    default:
      return ['none', 'per_token', 'per_call', 'per_image', 'per_million_characters', 'per_audio_minute']
  }
}

export function billingModeLabel(mode: RouteBillingMode): string {
  switch (mode) {
    case 'none':
      return m.billing_mode_none()
    case 'per_call':
      return m.billing_mode_per_call()
    case 'per_token':
      return m.billing_mode_per_token()
    case 'per_image':
      return m.billing_mode_per_image()
    case 'per_million_characters':
      return m.billing_mode_per_million_characters()
    case 'per_audio_minute':
      return m.billing_mode_per_audio_minute()
  }
}

export function billingUnitSuffix(mode: UnitBillingMode): string {
  switch (mode) {
    case 'per_call':
      return m.billing_unit_per_call()
    case 'per_image':
      return m.billing_unit_per_image()
    case 'per_million_characters':
      return m.billing_unit_per_million_characters()
    case 'per_audio_minute':
      return m.billing_unit_per_audio_minute()
  }
}

export function billingUnitHelp(mode: UnitBillingMode): string {
  switch (mode) {
    case 'per_call':
      return m.billing_per_call_help()
    case 'per_image':
      return m.billing_per_image_help()
    case 'per_million_characters':
      return m.billing_per_million_characters_help()
    case 'per_audio_minute':
      return m.billing_per_audio_minute_help()
  }
}

export function routeBillingDraftFromModel(billing: RouteBilling | null | undefined): RouteBillingDraft {
  if (!billing) {
    return { mode: 'none', amount: '', currency: 'usd', peak: null, price: emptyPriceForm() }
  }
  if (billing.mode === 'per_token') {
    return { mode: 'per_token', amount: '', currency: 'usd', peak: null, price: priceFormFromCost(billing.price) }
  }
  if (billing.mode === 'per_call') {
    return {
      mode: 'per_call',
      amount: billing.amount,
      currency: billing.currency,
      peak: null,
      price: emptyPriceForm(),
    }
  }
  return {
    mode: billing.mode,
    amount: billing.amount,
    currency: billing.currency,
    peak: billing.peak ? peakFromCost(billing.peak) : null,
    price: emptyPriceForm(),
  }
}

export function validateUnitBillingAmount(amount: string): string {
  const value = amount.trim()
  return nonNegativeDecimalPattern.test(value) && Number(value) >= 0 ? '' : m.billing_amount_invalid()
}

export function buildRouteBilling(
  draft: RouteBillingDraft,
): { billing: RouteBilling | null; errors: string[] } {
  if (draft.mode === 'none') {
    return { billing: null, errors: [] }
  }
  if (draft.mode === 'per_token') {
    const result = buildModelCostJson(draft.price)
    if (!result.value) {
      return { billing: null, errors: result.errors.length > 0 ? result.errors : [m.billing_price_invalid()] }
    }
    return { billing: { mode: 'per_token', price: result.value }, errors: [] }
  }

  const errors: string[] = []
  const amountIssue = validateUnitBillingAmount(draft.amount)
  if (amountIssue) errors.push(amountIssue)

  if (draft.mode === 'per_call') {
    if (errors.length > 0) return { billing: null, errors }
    return {
      billing: { mode: 'per_call', amount: draft.amount.trim(), currency: draft.currency },
      errors: [],
    }
  }

  if (draft.peak) {
    errors.push(...validatePeakForm(draft.peak))
  }
  if (errors.length > 0) return { billing: null, errors }

  return {
    billing: {
      mode: draft.mode,
      amount: draft.amount.trim(),
      currency: draft.currency,
      ...(draft.peak ? { peak: peakFormJson(draft.peak) } : {}),
    },
    errors: [],
  }
}
