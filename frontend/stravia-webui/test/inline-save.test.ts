import { expect, test } from 'bun:test'

import { inlineSaveKeyAction, reconcileInlineDraft } from '../src/lib/inline-save'

function key(key: string, isComposing: boolean): KeyboardEvent {
  return Object.assign(new Event('keydown', { cancelable: true }), { key, isComposing }) as KeyboardEvent
}

test('Enter saves a changed value and Escape restores it', () => {
  expect(inlineSaveKeyAction(key('Enter', false), { dirty: true, saving: false })).toBe('save')
  expect(inlineSaveKeyAction(key('Escape', false), { dirty: true, saving: false })).toBe('revert')
})

test('keys are ignored without a change, while saving, or during IME composition', () => {
  expect(inlineSaveKeyAction(key('Enter', false), { dirty: false, saving: false })).toBeNull()
  expect(inlineSaveKeyAction(key('Escape', false), { dirty: false, saving: false })).toBeNull()
  expect(inlineSaveKeyAction(key('Enter', false), { dirty: true, saving: true })).toBeNull()
  expect(inlineSaveKeyAction(key('Escape', false), { dirty: true, saving: true })).toBeNull()
  expect(inlineSaveKeyAction(key('Enter', true), { dirty: true, saving: false })).toBeNull()
  expect(inlineSaveKeyAction(key('a', false), { dirty: true, saving: false })).toBeNull()
})

test('an untouched draft follows the saved value while an edited draft is kept', () => {
  expect(reconcileInlineDraft({ draft: '30', previousSaved: '30', nextSaved: '45' })).toBe('45')
  expect(reconcileInlineDraft({ draft: '31', previousSaved: '30', nextSaved: '45' })).toBe('31')
  expect(reconcileInlineDraft({ draft: '30', previousSaved: '30', nextSaved: '30' })).toBe('30')
})
