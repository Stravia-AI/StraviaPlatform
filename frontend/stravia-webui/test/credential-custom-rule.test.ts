import { expect, test } from 'bun:test'
import { customRuleFieldError, draftFromRule, draftToInput, emptyDraft } from '../src/lib/credential-custom-rule'

test('exact matching preserves whitespace and ignores invalid settings in the hidden pattern', () => {
  const draft = { ...emptyDraft(), name: 'Private', text: '  secret\n', secretGroup: '-1', minEntropy: 'not a number' }
  expect(draftToInput(draft)).toEqual({
    name: 'Private',
    enabled: true,
    description: '',
    spec: { mode: 'simple', text: '  secret\n' },
  })
  draft.mode = 'pattern'
  expect(draftToInput(draft)).toMatchObject({ field: 'secret_group' })
  draft.secretGroup = ''
  expect(draftToInput(draft)).toMatchObject({ field: 'min_entropy' })
})

test('editing a pattern distinguishes zero entropy from an unset threshold and strips inactive text', () => {
  const draft = draftFromRule({
    id: 'private',
    name: 'Internal',
    description: '',
    enabled: true,
    created_at: 1,
    updated_at: 1,
    spec: { mode: 'pattern', regex: 'internal-(.+)', secret_group: 1, keywords: ['internal'], min_entropy: 0 },
  })
  draft.text = 'not-for-submission'
  draft.keywords = 'one, , two\nthree '
  expect(draftToInput(draft)).toEqual({
    name: 'Internal',
    description: '',
    enabled: true,
    spec: {
      mode: 'pattern',
      regex: 'internal-(.+)',
      secret_group: 1,
      keywords: ['one', 'two', 'three'],
      min_entropy: 0,
    },
  })
  draft.minEntropy = ' '
  expect(draftToInput(draft)).toMatchObject({ spec: { min_entropy: null } })
})

test('unknown fields and reasons remain form errors rather than disappearing into a nonexistent control', () => {
  const code = 'custom_credential_rule_invalid'
  expect(customRuleFieldError({ code, params: { field: 'metadata', reason: 'too_long' } })).toBeNull()
  expect(customRuleFieldError({ code, params: { field: 'description', reason: 'unsupported' } })).toBeNull()
})
