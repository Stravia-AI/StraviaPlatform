import { describe, expect, test } from 'bun:test'
import {
  HIT_RECORDS_REFRESH_MS,
  HIT_REUSE_PAGE_SIZE,
  appendHitRecords,
  displayRuleSets,
  entrySegments,
  hitQueryFailure,
  hitsCoverRules,
  hitRecordsRefreshDelay,
  hitSourceKind,
  previewHits,
  refreshHitRecords,
  requestLogPath,
  reusePageBounds,
  segmentOwner,
  uniqueHits,
} from '../src/lib/credential-hit-records'
import type { CredentialHitMatch, CredentialDiscoveryRecord } from '../src/lib/types'

function record(id: string, createdAt: number): CredentialDiscoveryRecord {
  return {
    id,
    created_at: createdAt,
    interaction_id: `interaction-${id}`,
    run_id: `run-${id}`,
    api_key_name: 'key',
    rule_sets: ['builtin'],
    rule_ids: ['github-pat'],
    hits: [{ rule_id: 'github-pat', source_type: 'user_message', latest_input: true }],
    omitted_hits: 0,
    linkable: true,
  }
}

const ids = (records: CredentialDiscoveryRecord[]) => records.map((item) => item.id)

const page = (items: CredentialDiscoveryRecord[], next: string | null) => ({ items, next_cursor: next })
const loadedRows = (items: CredentialDiscoveryRecord[], cursor: string | null = 'tail') => ({
  items,
  nextCursor: cursor,
})

function match(overrides: Partial<CredentialHitMatch> = {}): CredentialHitMatch {
  return {
    rule_id: 'github-pat',
    start: 0,
    end: 1,
    start_line: 1,
    start_column: 1,
    end_line: 1,
    end_column: 2,
    hit: false,
    ...overrides,
  }
}

describe('refreshHitRecords', () => {
  test('puts new mappings in front and keeps the loaded rows and cursor untouched', () => {
    const loaded = loadedRows([record('c', 300), record('b', 200), record('a', 100)])
    const merged = refreshHitRecords(loaded, page([record('e', 500), record('d', 400), record('c', 300)], 'head'))
    expect(ids(merged.items)).toEqual(['e', 'd', 'c', 'b', 'a'])
    expect(merged.nextCursor).toBe('tail')
  })

  test('does not duplicate a mapping that is already in the loaded rows', () => {
    const loaded = loadedRows([record('c', 300), record('b', 200), record('a', 100)])
    const merged = refreshHitRecords(loaded, page([record('a', 600), record('c', 300)], 'head'))
    expect(ids(merged.items)).toEqual(['a', 'c', 'b'])
    expect(merged.items.filter((item) => item.id === 'a')).toHaveLength(1)
  })

  test('starts over from the first page when a whole page of new mappings arrived between refreshes', () => {
    const loaded = loadedRows([record('c', 300), record('b', 200)], 'old-tail')
    const merged = refreshHitRecords(loaded, page([record('z', 900), record('y', 800)], 'new-tail'))
    expect(ids(merged.items)).toEqual(['z', 'y'])
    expect(merged.nextCursor).toBe('new-tail')
  })

  test('trusts the first page when it is the whole list, dropping rows that expired and the stale cursor', () => {
    const loaded = loadedRows([record('b', 200), record('a', 100)])
    const merged = refreshHitRecords(loaded, page([record('b', 200)], null))
    expect(ids(merged.items)).toEqual(['b'])
    expect(merged.nextCursor).toBeNull()
  })

  test('adopts the first page and its cursor when nothing was loaded yet', () => {
    const merged = refreshHitRecords(loadedRows([], null), page([record('a', 100)], 'next'))
    expect(ids(merged.items)).toEqual(['a'])
    expect(merged.nextCursor).toBe('next')
  })

  test('drops loaded rows that slid out of a rolling window start but keeps the cursor', () => {
    const loaded = loadedRows([record('c', 300), record('b', 200), record('a', 100)])
    const merged = refreshHitRecords(loaded, page([record('d', 400), record('c', 300)], 'head'), 200)
    expect(ids(merged.items)).toEqual(['d', 'c', 'b'])
    expect(merged.nextCursor).toBe('tail')
  })
})

describe('appendHitRecords', () => {
  test('skips rows that a refresh already moved to the head while the page was loading', () => {
    const loaded = [record('x', 900), record('c', 300)]
    expect(ids(appendHitRecords(loaded, [record('c', 300), record('b', 200)]))).toEqual(['x', 'c', 'b'])
  })
})

describe('hitRecordsRefreshDelay', () => {
  test('waits out the remainder of the refresh period', () => {
    expect(hitRecordsRefreshDelay(1_000, 1_000 + 10_000)).toBe(HIT_RECORDS_REFRESH_MS - 10_000)
  })

  test('refreshes immediately once the period has already elapsed', () => {
    expect(hitRecordsRefreshDelay(1_000, 1_000 + HIT_RECORDS_REFRESH_MS + 5)).toBe(0)
  })
})

describe('hitSourceKind', () => {
  test('separates replayed user messages from the latest input', () => {
    expect(hitSourceKind({ source_type: 'user_message', latest_input: false })).toBe('history_user_message')
    expect(hitSourceKind({ source_type: 'user_message', latest_input: true })).toBe('user_message')
  })

  test('keeps user messages from legacy events, which carry no locator, as plain user messages', () => {
    expect(hitSourceKind({ source_type: 'user_message' })).toBe('user_message')
  })

  test('leaves other sources unchanged', () => {
    expect(hitSourceKind({ source_type: 'tool_result', latest_input: false })).toBe('tool_result')
  })
})

describe('uniqueHits', () => {
  test('shows a rule once per displayed source even when legacy and new events disagree on the latest input flag', () => {
    const hits = [
      { rule_id: 'github-pat', source_type: 'user_message' },
      { rule_id: 'github-pat', source_type: 'user_message', latest_input: true },
      { rule_id: 'github-pat', source_type: 'user_message', latest_input: false },
      { rule_id: 'github-pat', source_type: 'tool_result' },
    ]
    expect(uniqueHits(hits)).toEqual([hits[0], hits[2], hits[3]])
  })
})

describe('previewHits', () => {
  test('collapses extra pairs and adds the locators omitted during capture', () => {
    const hits = [
      { rule_id: 'a', source_type: 'tool_result' },
      { rule_id: 'a', source_type: 'tool_result' },
      { rule_id: 'a', source_type: 'tool_arguments' },
      { rule_id: 'b', source_type: 'tool_result' },
      { rule_id: 'c', source_type: 'user_message', latest_input: true },
    ]
    const preview = previewHits(hits, 4)
    expect(preview.hits).toEqual([hits[0], hits[2], hits[3]])
    expect(preview.hidden).toBe(5)
  })

  test('shows everything and no counter when the record fits', () => {
    const preview = previewHits([{ rule_id: 'a', source_type: 'tool_result' }], 0)
    expect(preview).toEqual({ hits: [{ rule_id: 'a', source_type: 'tool_result' }], hidden: 0 })
  })
})

describe('displayRuleSets', () => {
  test('deduplicates and puts built-in before custom', () => {
    expect(displayRuleSets(['custom', 'builtin', 'custom'])).toEqual(['builtin', 'custom'])
    expect(displayRuleSets([])).toEqual([])
  })
})

describe('hitsCoverRules', () => {
  const hits = [
    { rule_id: 'a', source_type: 'tool_result' },
    { rule_id: 'b', source_type: 'user_message', latest_input: true },
  ]

  test('is covered when every creating rule appears in a hit', () => {
    expect(hitsCoverRules(['a', 'b'], hits)).toBe(true)
    expect(hitsCoverRules(['b'], hits)).toBe(true)
  })

  test('keeps creating rules whose hits were omitted or never recorded', () => {
    expect(hitsCoverRules(['a', 'c'], hits)).toBe(false)
    expect(hitsCoverRules(['a'], [])).toBe(false)
  })

  test('has nothing to show when no rule created the mapping', () => {
    expect(hitsCoverRules([], [])).toBe(true)
  })
})

describe('entrySegments', () => {
  test('splits plain text, other matches and hit matches by UTF-16 offsets', () => {
    const text = 'abSECRETcd'
    const matches = [match({ start: 2, end: 8, hit: true }), match({ start: 0, end: 2, hit: false, rule_id: 'other' })]
    const segments = entrySegments(text, matches)
    expect(segments).toEqual([
      { text: 'ab', kind: 'match', matchIndex: 1 },
      { text: 'SECRET', kind: 'hit', matchIndex: 0 },
      { text: 'cd', kind: 'plain', matchIndex: null },
    ])
  })

  test('clamps overlapping matches to the remaining range', () => {
    const segments = entrySegments('abcdefghij', [
      match({ start: 0, end: 6 }),
      match({ start: 4, end: 10, rule_id: 'second' }),
    ])
    expect(segments).toEqual([
      { text: 'abcdef', kind: 'match', matchIndex: 0 },
      { text: 'ghij', kind: 'match', matchIndex: 1 },
    ])
  })

  test('renders a merged mask token once when several matches share its span', () => {
    const segments = entrySegments('before••••••after', [
      match({ start: 6, end: 12, hit: true }),
      match({ start: 6, end: 12, hit: false, rule_id: 'second' }),
    ])
    expect(segments).toEqual([
      { text: 'before', kind: 'plain', matchIndex: null },
      { text: '••••••', kind: 'hit', matchIndex: 0 },
      { text: 'after', kind: 'plain', matchIndex: null },
    ])
  })

  test('ignores empty, negative and out-of-range matches', () => {
    const text = 'abc'
    expect(entrySegments(text, [])).toEqual([{ text: 'abc', kind: 'plain', matchIndex: null }])
    expect(
      entrySegments(text, [
        match({ start: 1, end: 1 }),
        match({ start: -3, end: -1 }),
        match({ start: 5, end: 8 }),
        match({ start: 0, end: 2 }),
      ]),
    ).toEqual([
      { text: 'ab', kind: 'match', matchIndex: 3 },
      { text: 'c', kind: 'plain', matchIndex: null },
    ])
  })

  test('returns nothing for an empty entry', () => {
    expect(entrySegments('', [match({ start: 0, end: 1 })])).toEqual([])
  })
})

describe('segmentOwner', () => {
  test('a match with its own segment owns itself', () => {
    const matches = [match({ start: 2, end: 8 }), match({ start: 0, end: 2, rule_id: 'other' })]
    const segments = entrySegments('abSECRETcd', matches)
    expect(segmentOwner(segments, matches, 0)).toBe(0)
    expect(segmentOwner(segments, matches, 1)).toBe(1)
  })

  test('matches merged into one mask token resolve to the segment that renders it', () => {
    const matches = [match({ start: 6, end: 12, hit: true }), match({ start: 6, end: 12, rule_id: 'second' })]
    const segments = entrySegments('before••••••after', matches)
    expect(segmentOwner(segments, matches, 1)).toBe(0)
  })

  test('a partially overlapping match resolves to the segment it overlaps', () => {
    const matches = [match({ start: 0, end: 6 }), match({ start: 4, end: 10, rule_id: 'second' })]
    const segments = entrySegments('abcdefghij', matches)
    expect(segmentOwner(segments, matches, 1)).toBe(1)
    const swallowed = [match({ start: 0, end: 10 }), match({ start: 3, end: 5, rule_id: 'inner' })]
    expect(segmentOwner(entrySegments('abcdefghij', swallowed), swallowed, 1)).toBe(0)
  })

  test('returns null for a match outside the text or an unknown index', () => {
    const matches = [match({ start: 1, end: 3 }), match({ start: 8, end: 9, rule_id: 'beyond' })]
    const segments = entrySegments('abcd', matches)
    expect(segmentOwner(segments, matches, 1)).toBeNull()
    expect(segmentOwner(segments, matches, 5)).toBeNull()
  })
})

describe('reusePageBounds', () => {
  test('uses a one-based closed range for full and partial pages', () => {
    expect(reusePageBounds(0, HIT_REUSE_PAGE_SIZE, 10, 23)).toEqual({ start: 1, end: 10 })
    expect(reusePageBounds(1, HIT_REUSE_PAGE_SIZE, 10, 23)).toEqual({ start: 11, end: 20 })
    expect(reusePageBounds(2, HIT_REUSE_PAGE_SIZE, 3, 23)).toEqual({ start: 21, end: 23 })
  })

  test('has no range for an empty list or a page past the total', () => {
    expect(reusePageBounds(0, HIT_REUSE_PAGE_SIZE, 0, 0)).toBeNull()
    expect(reusePageBounds(3, HIT_REUSE_PAGE_SIZE, 0, 23)).toBeNull()
    expect(reusePageBounds(0, HIT_REUSE_PAGE_SIZE, 10, 0)).toBeNull()
  })
})

describe('requestLogPath', () => {
  test('links to the request observation and keeps the credential highlight entry', () => {
    expect(requestLogPath('interaction/a b')).toBe(
      '/admin/logs?interaction=interaction%2Fa%20b&highlight=credential-hits',
    )
  })
})

describe('hitQueryFailure', () => {
  test('separates an expired record from a temporary failure', () => {
    expect(hitQueryFailure({ status: 404 })).toBe('gone')
    expect(hitQueryFailure(Object.assign(new Error('missing'), { status: 404 }))).toBe('gone')
    expect(hitQueryFailure({ status: 503 })).toBe('failed')
    expect(hitQueryFailure(new Error('network'))).toBe('failed')
    expect(hitQueryFailure(null)).toBe('failed')
  })

  test('recognises the reveal-forbidden response and keeps other 403s generic', () => {
    expect(hitQueryFailure({ status: 403, code: 'credential_reveal_forbidden' })).toBe('forbidden')
    expect(
      hitQueryFailure(
        Object.assign(new Error('credential_reveal_forbidden'), { status: 403, code: 'credential_reveal_forbidden' }),
      ),
    ).toBe('forbidden')
    expect(hitQueryFailure({ status: 403, code: 'other_forbidden' })).toBe('failed')
    expect(hitQueryFailure({ status: 403 })).toBe('failed')
    expect(hitQueryFailure({ status: 500, code: 'credential_reveal_forbidden' })).toBe('failed')
  })
})
