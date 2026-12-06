import { describe, expect, test } from 'bun:test'

import {
  buildRouteBilling,
  orderedBillingModesForPurpose,
  routeBillingDraftFromModel,
  supportsUnitPeakPricing,
} from '../src/lib/route-billing-form'

describe('route billing form', () => {
  test('orders billing modes per route purpose with primary unit mode first after unbilled', () => {
    expect(orderedBillingModesForPurpose('inference')[1]).toBe('per_token')
    expect(orderedBillingModesForPurpose('image_generation')[1]).toBe('per_image')
    expect(orderedBillingModesForPurpose('audio_speech')[1]).toBe('per_million_characters')
    expect(orderedBillingModesForPurpose('audio_transcription')[1]).toBe('per_audio_minute')
    expect(orderedBillingModesForPurpose('web_search')[1]).toBe('per_call')
    expect(orderedBillingModesForPurpose('audio_speech')).toHaveLength(6)
  })

  test('round-trips per_image, per_million_characters, and per_audio_minute with optional peak pricing', () => {
    const unitModes = ['per_image', 'per_million_characters', 'per_audio_minute'] as const
    for (const mode of unitModes) {
      expect(supportsUnitPeakPricing(mode)).toBe(true)
      const draft = routeBillingDraftFromModel({
        mode,
        amount: '15.50',
        currency: 'usd',
        peak: {
          timezone: 'Asia/Shanghai',
          multiplier: '1.5',
          weekdays: [1, 2, 3, 4, 5],
          ranges: [{ start: '09:00', end: '18:00' }],
        },
      })
      const built = buildRouteBilling(draft)
      expect(built.errors).toEqual([])
      expect(built.billing).toEqual({
        mode,
        amount: '15.50',
        currency: 'usd',
        peak: {
          timezone: 'Asia/Shanghai',
          multiplier: '1.5',
          weekdays: [1, 2, 3, 4, 5],
          ranges: [{ start: '09:00', end: '18:00' }],
        },
      })
    }
  })

  test('per_call omits peak pricing and rejects invalid amounts', () => {
    expect(supportsUnitPeakPricing('per_call')).toBe(false)
    const draft = routeBillingDraftFromModel({ mode: 'per_call', amount: '0.02', currency: 'custom' })
    expect(buildRouteBilling(draft)).toEqual({
      billing: { mode: 'per_call', amount: '0.02', currency: 'custom' },
      errors: [],
    })

    draft.amount = '-1'
    expect(buildRouteBilling(draft).errors.length).toBeGreaterThan(0)
  })
})
