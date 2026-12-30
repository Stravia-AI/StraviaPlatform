import { describe, expect, test } from 'bun:test'
import contractFixture from './fixtures/prefix-diagnostics-contract.json'
import { observationEventSummary } from '../src/lib/observation-event-summary'
import {
  diagnosticCacheRatio,
  simplePrefixSummary,
  extractPrefixDiagnosticsList,
  extractRunPrefixDiagnostics,
  formatPrefixDiagnostics,
  parsePrefixDiagnostics,
  prefixAffinitySourceLabel,
} from '../src/lib/observation-prefix-diagnostics'
import { getLocale, overwriteGetLocale, setLocale } from '../src/lib/paraglide/runtime.js'
import type { ObservationEvent, PrefixDiagnosticsCheckpoint } from '../src/lib/types/observation'

test('cache share uses management input including cache writes, never raw provider counts', () => {
  // Anthropic: 10 ordinary + 10 written + 80 read; OpenAI/Gemini: 100 total including 80 read.
  for (const write of [10, 0, null]) {
    expect(diagnosticCacheRatio({ input_tokens: 20, cache_read_tokens: 80, cache_write_tokens: write })).toBe(0.8)
  }
  const usage = { input_tokens: 0, cache_read_tokens: 100, cache_write_tokens: null }
  expect(diagnosticCacheRatio(usage)).toBe(1)
  expect(diagnosticCacheRatio({ ...usage, input_tokens: 10, cache_read_tokens: 0 })).toBe(0)
  expect(diagnosticCacheRatio({ ...usage, cache_read_tokens: 0 })).toBeNull()
  expect(diagnosticCacheRatio({ ...usage, cache_read_tokens: null })).toBeNull()
  for (const input_tokens of [null, -1, Number.MAX_SAFE_INTEGER, Infinity])
    expect(diagnosticCacheRatio({ ...usage, input_tokens })).toBeNull()
  expect(
    diagnosticCacheRatio({
      ...usage,
      coverage: {
        attempt_count: 2,
        missing_input_tokens: 1,
        missing_cache_read_tokens: 0,
        missing_cache_write_tokens: 0,
        missing_output_tokens: 0,
        missing_reasoning_tokens: 0,
      },
    }),
  ).toBeNull()
})

test('continuation and cache evidence do not require a prefix baseline; unknown is not zero', () => {
  const resumed = {
    ...fullCheckpoint,
    provider_switched: false,
    matched_prefix_units: null,
    divergence_item_index: null,
    continuation_trimmed_items: 5,
    mid_conv_system_downgraded_count: null,
    protected_reasoning_stripped_count: 0,
    configuration_updates_removed_count: 0,
  }
  expect(simplePrefixSummary(resumed).context).toBe('Resumed · Prefix cache · 8 items (5 not resent)')
  expect(simplePrefixSummary({ ...resumed, affinity_source: 'continuation' }).context).toBe(
    'Resumed · 8 items (5 not resent)',
  )
  expect(simplePrefixSummary({ ...resumed, affinity_source: null, continuation_trimmed_items: 0 }).context).toBe(
    '8 items',
  )
  expect(simplePrefixSummary(resumed).changes).toEqual([])
  expect(simplePrefixSummary(fullCheckpoint).changes.length).toBeGreaterThan(2)
  expect(
    formatPrefixDiagnostics({ ...resumed, mid_conv_system_downgraded_count: 0 }).layer2.find(
      (x) => x.key === 'mid_conv_system_downgraded_count',
    )?.value,
  ).toBe('0')
})

function makeEvent(sequence: number, kind: string, payload: unknown): ObservationEvent {
  return {
    sequence,
    kind,
    payload,
    occurred_at: sequence * 1000,
    interaction_id: 'interaction-1',
    run_id: 'run-1',
    rejection_id: null,
  }
}

const fullCheckpoint: PrefixDiagnosticsCheckpoint = {
  checkpoint: 'prefix_diagnostics',
  controls_hash_prefix: '0123456789abcdef',
  total_items: 8,
  total_units: 12,
  matched_prefix_units: 6,
  divergence_item_index: 3,
  affinity_source: 'prefix_cache',
  trajectory_epoch: 2,
  provider_switched: true,
  protected_reasoning_stripped_count: 1,
  configuration_updates_removed_count: 2,
  mid_conv_system_downgraded_count: 1,
  inline_boundary_preserved: true,
  continuation_trimmed_items: 4,
}

const minimalCheckpoint: PrefixDiagnosticsCheckpoint = {
  checkpoint: 'prefix_diagnostics',
  controls_hash_prefix: 'fedcba9876543210',
  total_items: 2,
  total_units: 3,
  trajectory_epoch: 0,
  provider_switched: false,
  protected_reasoning_stripped_count: 0,
  configuration_updates_removed_count: 0,
  inline_boundary_preserved: false,
  continuation_trimmed_items: 0,
}

describe('parsePrefixDiagnostics & extractors', () => {
  test('matches backend-serialized PrefixDiagnostics contract fixture byte-for-byte', () => {
    const parsedFull = parsePrefixDiagnostics(contractFixture.full)
    expect(parsedFull).toEqual({
      checkpoint: 'prefix_diagnostics',
      controls_hash_prefix: '0123456789abcdef',
      total_items: 8,
      total_units: 15,
      matched_prefix_units: 12,
      divergence_item_index: 6,
      affinity_source: 'prefix_cache',
      trajectory_epoch: 2,
      provider_switched: true,
      protected_reasoning_stripped_count: 3,
      configuration_updates_removed_count: 1,
      mid_conv_system_downgraded_count: 1,
      inline_boundary_preserved: true,
      continuation_trimmed_items: 4,
    })

    const parsedMinimal = parsePrefixDiagnostics(contractFixture.minimal)
    expect(parsedMinimal).toEqual({
      checkpoint: 'prefix_diagnostics',
      controls_hash_prefix: 'fedcba9876543210',
      total_items: 2,
      total_units: 4,
      matched_prefix_units: null,
      divergence_item_index: null,
      affinity_source: null,
      trajectory_epoch: 0,
      provider_switched: false,
      protected_reasoning_stripped_count: 0,
      configuration_updates_removed_count: 0,
      mid_conv_system_downgraded_count: null,
      inline_boundary_preserved: false,
      continuation_trimmed_items: 0,
    })
  })

  test('parses complete and minimal payloads while preserving absent optional baselines as null', () => {
    expect(parsePrefixDiagnostics(fullCheckpoint)).toEqual(fullCheckpoint)
    expect(parsePrefixDiagnostics({ payload: fullCheckpoint })).toEqual(fullCheckpoint)

    const parsedMinimal = parsePrefixDiagnostics(minimalCheckpoint)
    expect(parsedMinimal).toEqual({
      ...minimalCheckpoint,
      matched_prefix_units: null,
      divergence_item_index: null,
      affinity_source: null,
      mid_conv_system_downgraded_count: null,
    })
    // 缺省字段不得被伪造为 0。
    expect(parsedMinimal?.matched_prefix_units).toBeNull()
    expect(parsedMinimal?.mid_conv_system_downgraded_count).toBeNull()
  })

  test('rejects legacy/unrelated checkpoints and malformed values', () => {
    expect(parsePrefixDiagnostics({ checkpoint: 'routing_selection', route_id: 'r1' })).toBeNull()
    expect(parsePrefixDiagnostics({ ...minimalCheckpoint, total_units: -1 })).toBeNull()
    expect(parsePrefixDiagnostics({ ...minimalCheckpoint, matched_prefix_units: -2 })).toBeNull()
    expect(parsePrefixDiagnostics({ ...minimalCheckpoint, controls_hash_prefix: '   ' })).toBeNull()
    expect(parsePrefixDiagnostics({ ...minimalCheckpoint, provider_switched: 'yes' })).toBeNull()
  })

  test('extractRunPrefixDiagnostics returns empty array on legacy traces and extracts in order when present', () => {
    expect(
      extractRunPrefixDiagnostics({
        events: [
          makeEvent(1, 'run_admitted', {}),
          makeEvent(2, 'checkpoint', { stage: 'routing' }),
          makeEvent(3, 'run_finished', { status: 'completed' }),
        ],
      }),
    ).toEqual([])

    const extracted = extractRunPrefixDiagnostics({
      events: [
        makeEvent(1, 'checkpoint', minimalCheckpoint),
        makeEvent(2, 'checkpoint', { stage: 'legacy' }),
        makeEvent(3, 'checkpoint', fullCheckpoint),
      ],
    })
    expect(extracted).toHaveLength(2)
    expect(extracted[0].controls_hash_prefix).toBe('fedcba9876543210')
    expect(extracted[1].controls_hash_prefix).toBe('0123456789abcdef')

    const projected = extractRunPrefixDiagnostics({
      prefix_diagnostics: [contractFixture.full],
      events: [makeEvent(1, 'checkpoint', minimalCheckpoint)],
    })
    expect(projected).toHaveLength(1)
    expect(projected[0].controls_hash_prefix).toBe('0123456789abcdef')
    expect(projected[0].total_items).toBe(8)

    expect(
      extractPrefixDiagnosticsList([{ checkpoint: 'platform_step', step: 's', outcome: 'ok' }, fullCheckpoint]),
    ).toEqual([fullCheckpoint])
  })
})

describe('formatPrefixDiagnostics & i18n (en-US / zh-CN)', () => {
  test('formats Layer 1 and Layer 2 with real values and never fabricates 0 when baselines are absent', async () => {
    const previousLocale = getLocale()
    try {
      await setLocale('en-US', { reload: false })
      const fullEn = formatPrefixDiagnostics(fullCheckpoint)
      expect(fullEn.affinitySourceLabel).toBe('Prefix cache')
      expect(fullEn.providerSwitched).toBe(true)
      expect(fullEn.layer1.find((item) => item.key === 'prefix_match')?.value).toBe('6 / 12')
      expect(fullEn.layer1.find((item) => item.key === 'divergence_item_index')?.value).toBe('Item #3')
      expect(fullEn.layer2.find((item) => item.key === 'trajectory_epoch')?.value).toBe('#2')
      expect(fullEn.layer2.find((item) => item.key === 'mid_conv_system_downgraded_count')?.value).toBe('1')

      const minParsed = parsePrefixDiagnostics(minimalCheckpoint)!
      const minEn = formatPrefixDiagnostics(minParsed)
      expect(minEn.affinitySourceLabel).toBeNull()
      expect(minEn.layer1.find((item) => item.key === 'prefix_match')?.value).toBe('Not compared · 3 units')
      expect(minEn.layer1.find((item) => item.key === 'divergence_item_index')?.value).toBe('—')
      expect(minEn.layer1.find((item) => item.key === 'affinity_source')?.value).toBe('—')
      expect(minEn.layer2.find((item) => item.key === 'mid_conv_system_downgraded_count')?.value).toBe('Not measured')

      // 有基线且无分叉时应明确提示完全匹配。
      const exactMatch = formatPrefixDiagnostics({
        ...minParsed,
        matched_prefix_units: 3,
        divergence_item_index: null,
        affinity_source: 'conversation',
      })
      expect(exactMatch.layer1.find((item) => item.key === 'divergence_item_index')?.value).toBe('None (full match)')
      expect(prefixAffinitySourceLabel('conversation')).toBe('Same conversation')
      expect(prefixAffinitySourceLabel('continuation')).toBe('Resumed conversation')
      expect(prefixAffinitySourceLabel('last_selected')).toBe('Last selected')
      expect(prefixAffinitySourceLabel('continuation', true)).toBe('Resumed')
      expect(prefixAffinitySourceLabel(null, true)).toBe('No reuse source recorded')

      await setLocale('zh-CN', { reload: false })
      const fullZh = formatPrefixDiagnostics(fullCheckpoint)
      expect(fullZh.affinitySourceLabel).toBe('前缀缓存')
      expect(fullZh.layer1.find((item) => item.key === 'divergence_item_index')?.value).toBe('第 3 项')
      const minZh = formatPrefixDiagnostics(minParsed)
      expect(minZh.layer1.find((item) => item.key === 'prefix_match')?.value).toBe('未比对 · 共 3 单元')
      expect(minZh.layer2.find((item) => item.key === 'mid_conv_system_downgraded_count')?.value).toBe('未统计')
    } finally {
      overwriteGetLocale(() => previousLocale)
    }
  })

  test('observationEventSummary renders prefix_diagnostics checkpoints and preserves legacy stage checkpoints', async () => {
    const previousLocale = getLocale()
    try {
      await setLocale('en-US', { reload: false })
      const summary = observationEventSummary(makeEvent(4, 'checkpoint', fullCheckpoint))
      expect(summary.title).toBe('Prefix & cache diagnostics')
      expect(summary.tone).toBe('warning')
      expect(summary.facts).toContainEqual({ label: 'Routing reuse source', value: 'Prefix cache' })
      expect(summary.facts).toContainEqual({ label: 'Matched prefix units', value: '6 / 12' })
      expect(summary.facts).toContainEqual({ label: 'Divergence item', value: 'Item #3' })
      expect(summary.facts).toContainEqual({ label: 'Conversation stage', value: '#2' })
      expect(summary.facts).toContainEqual({ label: 'Provider switched', value: 'Switched' })

      const legacy = observationEventSummary(makeEvent(5, 'checkpoint', { stage: 'routing' }))
      expect(legacy.title).toBe('Diagnostic checkpoint recorded')
      expect(legacy.tone).toBe('neutral')
      expect(legacy.facts).toEqual([{ label: 'Stage', value: 'routing' }])
    } finally {
      overwriteGetLocale(() => previousLocale)
    }
  })
})
