import { expect, test } from 'bun:test'
import type { FingerprintDetail } from '#lib/generated/admin/types.gen.js'
import {
  WebUiExtensionRegistry,
  type ExtensionSlotPropsMap,
  type ProviderModelCatalogAvailabilityExtraSlotProps,
  type ProviderModelCatalogFiltersSlotProps,
  type ProviderModelEditorVerificationExtraSlotProps,
  type ProviderModelEditorVerificationResultExtraSlotProps,
} from '#lib/extensions/registry.js'
import {
  actionError,
  automaticLabel,
  bankVersionLabel,
  canRefreshBank,
  dirty,
  stateOf,
  states,
  targetForm,
  valid,
} from '../src/lib/components/provider-model-fingerprint/state'
import { formatLogTime } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'

const detail: FingerprintDetail = {
  model_id: 'a',
  revision: 1,
  target_mode: 'auto',
  top_k: 3,
  min_confidence: 0.8,
  reasoning_effort: 'off',
  status: {
    automatic_target_id: 'remote-id',
    automatic_match_kind: 'normalized',
    target_match_kind: 'normalized',
    last_samples: [],
    last_scores: [],
    state: 'untested',
  },
}

test('edits are scoped to one model and keep the original revision until save or discard', () => {
  const form = targetForm(detail)
  expect(dirty(detail, form)).toBe(false)
  const draft = { ...form, top_k: 5 }
  expect(dirty(detail, draft)).toBe(true)
  const refreshed = { ...detail, revision: 2, top_k: 1 }
  expect(targetForm(refreshed, draft)).toEqual(draft)
  expect(targetForm({ ...refreshed, model_id: 'b' }, draft)).toMatchObject({ model_id: 'b', top_k: 1, revision: 2 })
  expect(targetForm(refreshed)).toMatchObject({ top_k: 1, revision: 2 })
  expect(dirty(refreshed, targetForm(refreshed))).toBe(false)
  expect(valid(draft)).toBe(true)
  expect(valid({ ...draft, top_k: 2.5 })).toBe(false)
  expect(valid({ ...draft, min_confidence: 1.1 })).toBe(false)
})
test('uses the server automatic target and only reports the supplied probe state', () => {
  expect(automaticLabel(detail.status)).toBe(`${m.fp_auto()} · remote-id`)
  expect(automaticLabel({ ...detail.status, automatic_target_id: null, automatic_match_kind: 'unmatched' })).toBe(
    `${m.fp_auto()} · ${m.fp_unmatched()}`,
  )
  expect(stateOf()).toBe('untested')
  expect(stateOf(detail.status)).toBe('untested')
  expect(states[stateOf({ ...detail.status, active_probe: { run_id: 'r', started_at_unix_ms: 1 } })]()).toBe(
    m.fp_checking(),
  )
})
test('conflict and probe errors provide different recovery instructions', () => {
  expect(actionError({ status: 409 })).toBeUndefined()
  expect(actionError({ status: 409, code: 'fingerprint_revision_conflict' })).toBe(m.fp_conflict())
  expect(actionError({ status: 409, code: 'fingerprint_bank_unavailable' })).toBe(m.fp_bank_unavailable())
  expect(actionError({ status: 400, code: 'invalid_fingerprint_policy' })).toBe(m.fp_invalid_policy())
  expect(actionError({ status: 409, code: 'fingerprint_probe_in_progress' })).toBe(m.fp_progress())
  expect(actionError({ status: 409, code: 'fingerprint_model_ineligible' })).toBe(m.fp_ineligible())
  expect(actionError({ status: 400, code: 'invalid_fingerprint_target' })).toBe(m.fp_invalid())
})

test('only a loaded and writable reference bank can be refreshed', () => {
  const bank = { isFetching: false, isError: false, data: { read_only: false } }
  expect(canRefreshBank(bank)).toBe(true)
  expect(canRefreshBank({ ...bank, isFetching: true })).toBe(false)
  expect(canRefreshBank({ ...bank, isError: true })).toBe(false)
  expect(canRefreshBank({ ...bank, data: { read_only: true } })).toBe(false)
  expect(actionError({ code: 'fingerprint_probe_in_progress' }, true)).toBe(m.fp_bank_busy())
})

test('bank versions localize timestamps but preserve opaque identifiers and invalid dates', () => {
  const version = '2026-12-27T08:59:18.383Z'
  expect(bankVersionLabel(version, 'zh-CN')).toBe(formatLogTime(version, 'zh-CN'))
  expect(bankVersionLabel('2026-12-27T16:59:18.383+08:00', 'en-US')).toBe(formatLogTime(version, 'en-US'))
  for (const id of ['v3', '2026', '2026-02-30T00:00:00Z']) expect(bankVersionLabel(id, 'en-US')).toBe(id)
})

test('model slots export typed props and contribute nothing without capabilities', () => {
  type Slots = {
    'provider-model-catalog:availability-extra': ProviderModelCatalogAvailabilityExtraSlotProps
    'provider-model-catalog:filters': ProviderModelCatalogFiltersSlotProps
    'provider-model-editor:verification-extra': ProviderModelEditorVerificationExtraSlotProps
    'provider-model-editor:verification-result-extra': ProviderModelEditorVerificationResultExtraSlotProps
  }
  const slots: (keyof Slots)[] = [
    'provider-model-catalog:availability-extra',
    'provider-model-catalog:filters',
    'provider-model-editor:verification-extra',
    'provider-model-editor:verification-result-extra',
  ]
  const registry = new WebUiExtensionRegistry()
  for (const slot of slots) {
    const contract = (props: ExtensionSlotPropsMap[typeof slot]): Slots[typeof slot] => props
    expect(contract).toBeFunction()
    registry.register({
      id: slot,
      slots: [
        {
          id: slot,
          slot,
          capability: 'extra',
          component: () => {
            throw new Error('not mounted')
          },
        },
      ],
    })
    expect(registry.activeSlots([], slot)).toEqual([])
    expect(registry.activeSlots(['extra'], slot)).toHaveLength(1)
  }
})
