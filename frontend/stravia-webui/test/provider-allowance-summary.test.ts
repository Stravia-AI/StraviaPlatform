import { describe, expect, test } from 'bun:test'

import {
  effectiveAllowanceCondition,
  forecastBucket,
  hasTimelineReset,
  nextRelevantResetAt,
  projectedRemainingPercent,
  remainingPercent,
  summarizeForecast,
  summarizeAllowance,
  usableRemainingPercent,
} from '../src/lib/provider-allowance-summary'
import type { Allowance } from '../src/lib/types'

function allowance(overrides: Partial<Allowance>): Allowance {
  return {
    key: 'weekly',
    guarded: false,
    label: 'Weekly',
    kind: 'quota_window',
    forecast: { status: 'unknown' },
    ...overrides,
  }
}

describe('allowance forecast presentation', () => {
  test('keeps explicit exhaustion without a reset and ignores auxiliary zero forecasts', () => {
    const item = allowance({
      key: 'credits_balance',
      kind: 'balance',
      remaining: { value: 0, unit: 'currency', currency: 'USD' },
      condition: 'exhausted',
      forecast: { status: 'unknown' },
    })

    expect(effectiveAllowanceCondition(item)).toBe('exhausted')
    expect(forecastBucket(item)).toBe('exhausted')
    const aux = { ...item, condition: undefined, forecast: { status: 'will_exhaust' as const } }
    expect(forecastBucket(aux)).toBe('unknown')
    expect(forecastBucket({ ...aux, guarded: true })).toBe('exhausted')
    expect(forecastBucket({ ...aux, key: 'main', remaining: { value: -0.75, unit: 'credits' } })).toBe('exhausted')
  })

  test('a denied full session does not exhaust the longer weekly window', () => {
    const short = allowance({ key: '5h', condition: 'exhausted', used_percent: 100, upstream_allowed: false })
    const weekly = allowance({ condition: 'normal', used_percent: 30, forecast: { status: 'no_risk' } })
    const summary = summarizeAllowance({ status: 'fresh', allowances: [short, weekly], models: [] })
    expect(summary.windows.map((w) => w.risk)).toEqual([3, 0])
    expect(usableRemainingPercent(weekly)).toBe(70)
    expect(effectiveAllowanceCondition(weekly)).toBe('normal')
    expect(forecastBucket(weekly)).toBe('no_risk')
  })

  test('blocked session resets require a known future parent reset no later than the session', () => {
    const child = allowance({ key: '5h', blocked_by: 'weekly', reset_at: 300 })
    for (const reset_at of [undefined, -100, 100, 200, 400]) {
      expect(hasTimelineReset(child, [allowance({ reset_at })], 200)).toBe(false)
    }
    expect(hasTimelineReset(child, [allowance({ reset_at: 300 })], 200)).toBe(true)
  })

  test('a blocked 5h reading is not usable, normal or an additional alert', () => {
    const weekly = allowance({ condition: 'exhausted', reset_at: 500 })
    const short = allowance({
      key: '5h',
      condition: 'normal',
      blocked_by: 'weekly',
      reset_at: 100,
      used_percent: 5,
      forecast: { status: 'will_exhaust' },
    })
    const summary = summarizeAllowance({ status: 'fresh', allowances: [short, weekly], models: [] })
    expect(summary.earliestReset).toBe(500)
    expect(summary.windows.map((w) => w.risk)).toEqual([3, 0])
    expect(effectiveAllowanceCondition(short)).toBeUndefined()
    expect(usableRemainingPercent(short)).toBeUndefined()
  })

  test('classifies an empty window as exhausted even if the forecast still says it will exhaust', () => {
    const item = allowance({
      used_percent: 100,
      reset_at: 1_788_796_800_000,
      condition: 'exhausted',
      forecast: { status: 'will_exhaust', projected_remaining_percent: 0, exhausts_at: 1_788_700_000_000 },
    })

    expect(forecastBucket(item)).toBe('exhausted')
    expect(projectedRemainingPercent(item)).toBeUndefined()
    expect(usableRemainingPercent(item)).toBeUndefined()
    expect(remainingPercent(item)).toBe(0)
  })

  test('keeps disabled and unlimited readings without promoting them to active alerts or reset times', () => {
    const disabled = allowance({ label: 'Weekly (disabled)', condition: 'tight', used_percent: 95, reset_at: 10 })
    const unlimited = allowance({
      key: 'credits_unlimited',
      kind: 'balance',
      forecast: { status: 'will_exhaust' },
      reset_at: 20,
    })
    const active = allowance({ key: 'daily', condition: 'normal', used_percent: 30, reset_at: 40 })
    const summary = summarizeAllowance({ status: 'fresh', allowances: [disabled, unlimited, active], models: [] })
    expect(summary.windows.map(({ item }) => item)).toEqual([active, disabled, unlimited])
    expect(summary.state).toBe('normal')
    expect(summary.earliestReset).toBe(40)
    expect(summarizeAllowance({ status: 'fresh', allowances: [disabled], models: [] }).state).toBe('unknown')
  })

  test('previews a remaining count ahead of a window with only a reset time', () => {
    const missing = allowance({ key: 'a', reset_at: 10 })
    for (const value of [124, 0]) {
      const count = allowance({ key: 'b', remaining: { value, unit: 'unknown' } })
      const summary = summarizeAllowance({ status: 'fresh', allowances: [missing, count], models: [] })
      expect(summary.windows.map(({ item }) => item)).toEqual([count, missing])
    }
  })

  test('does not call a flat empty window no-risk', () => {
    const item = allowance({
      used_percent: 100,
      reset_at: 1_788_796_800_000,
      condition: 'exhausted',
      forecast: { status: 'no_risk', projected_remaining_percent: 0 },
    })

    expect(forecastBucket(item)).toBe('exhausted')
    expect(summarizeForecast([item])).toEqual({
      exhausted: 1,
      willExhaust: 0,
      noRisk: 0,
      unknown: 0,
      lowestProjected: undefined,
    })
  })

  test('keeps a still-available window that will run out as will-exhaust', () => {
    const item = allowance({
      used_percent: 80,
      reset_at: 1_788_883_200_000,
      condition: 'tight',
      forecast: { status: 'will_exhaust', projected_remaining_percent: 0, exhausts_at: 1_788_850_000_000 },
    })

    expect(forecastBucket(item)).toBe('will_exhaust')
    expect(projectedRemainingPercent(item)).toBe(0)
    expect(usableRemainingPercent(item)).toBe(20)
  })

  test('ignores exhausted windows when summarizing remaining and next reset', () => {
    const healthy = allowance({
      key: 'billing_cycle',
      used_percent: 53,
      reset_at: 1_788_000_000_000,
      condition: 'normal',
      forecast: { status: 'no_risk', projected_remaining_percent: 40 },
    })
    const empty = allowance({
      used_percent: 100,
      reset_at: 1_789_000_000_000,
      condition: 'exhausted',
      forecast: { status: 'will_exhaust', projected_remaining_percent: 0, exhausts_at: 1_788_500_000_000 },
    })
    const upcoming = allowance({
      key: '5h',
      used_percent: 70,
      reset_at: 1_788_200_000_000,
      condition: 'tight',
      forecast: { status: 'will_exhaust', projected_remaining_percent: 5, exhausts_at: 1_788_100_000_000 },
    })

    expect(summarizeForecast([healthy, empty, upcoming])).toEqual({
      exhausted: 1,
      willExhaust: 1,
      noRisk: 1,
      unknown: 0,
      lowestProjected: 5,
    })
    expect(nextRelevantResetAt([healthy, empty, upcoming])).toBe(empty.reset_at)
    expect(nextRelevantResetAt([healthy, upcoming])).toBe(upcoming.reset_at)
    expect(nextRelevantResetAt([healthy])).toBe(healthy.reset_at)
  })
})

test('only a persisted hold without account or model readings replaces a failed or missing sample', () => {
  const held = { reason: 'appeal_required' as const, held_at: '2026-12-01', updated_at: '2026-12-01' }
  const snapshot = {
    status: 'error' as const,
    error: { category: 'verification_required' as const, message: 'Verification required' },
    account_hold: held,
    allowances: [],
    models: [],
  }
  expect(summarizeAllowance(snapshot).state).toBe('held')
  expect(summarizeAllowance(undefined, held).state).toBe('held')
  expect(summarizeAllowance({ ...snapshot, account_hold: null }).state).toBe('failed')
  const readings = [allowance({ condition: 'tight' })]
  expect(summarizeAllowance({ ...snapshot, status: 'stale', allowances: readings }).state).toBe('stale')
  expect(summarizeAllowance({ ...snapshot, models: [{ model: 'Pro', allowances: readings }] }).state).toBe('stale')
})

test('ranks a model outage ahead of account forecasts without promoting historical windows to alerts', () => {
  const forecast = allowance({ used_percent: 70, reset_at: 300, forecast: { status: 'will_exhaust' } })
  const tight = allowance({ condition: 'tight', used_percent: 98, reset_at: 100 })
  const outage = allowance({ condition: 'exhausted', reset_at: 200, remaining: { value: 0, unit: 'requests' } })
  const snapshot = {
    status: 'fresh' as const,
    allowances: [tight, forecast],
    models: [{ model: 'Pro', allowances: [outage] }],
  }
  const summary = summarizeAllowance(snapshot)
  expect(summary.windows.map(({ item }) => item)).toEqual([outage, forecast, tight])
  expect(summary.windows[0].model).toBe('Pro')
  expect(summary.earliestReset).toBe(100)
  expect(summary.state).toBe('alert')
  expect(summarizeAllowance({ ...snapshot, status: 'stale' }).state).toBe('stale')
  expect(summarizeAllowance({ ...snapshot, status: 'error', allowances: [], models: [] }).state).toBe('failed')
  expect(summarizeAllowance(undefined).state).toBe('unchecked')
})
