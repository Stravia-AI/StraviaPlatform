import { describe, expect, test } from 'bun:test'
import { observationConversationActivities } from '../src/lib/observation-activities'
import { observationEventSummary } from '../src/lib/observation-event-summary'
import { runMetrics } from '../src/lib/observation-timeline'
import {
  formatPlatformToolDiagnostics,
  parsePlatformToolDiagnostics,
  platformToolResource,
  resolveExecutionBackend,
  shouldShowWorkerFilter,
} from '../src/lib/observation-worker'
import {
  clearedObservationFilters,
  ObservationWorkspaceController,
  type ObservationWorkspaceApi,
} from '../src/lib/observation-workspace'
import * as m from '../src/lib/paraglide/messages.js'
import type { ForestQuery, InteractionDetail, ObservationEvent, RunDetail } from '../src/lib/types/observation'

function event(sequence: number, kind: string, payload: unknown, occurredAt = sequence): ObservationEvent {
  return {
    sequence,
    kind,
    payload,
    occurred_at: occurredAt,
    interaction_id: 'int-1',
    run_id: 'run-1',
    rejection_id: null,
  }
}

describe('platform tool resource labels', () => {
  test('retains only a readable skill name, never a path, selector or response body', () => {
    const name = 'StraviaRead'
    const path = 'stravia://skills/demo-1/docs/a.md:cursor=private'
    expect(platformToolResource({ name, input: { path } })).toEqual({ kind: 'skill', slug: 'demo-1' })
    expect(platformToolResource({ name, input: { path: 'stravia://skills' } })).toEqual({ kind: 'skill', slug: null })
    expect(platformToolResource({ name, content: { path } })).toBeNull()
    expect(platformToolResource({ name: 'other', input: { path } })).toBeNull()
    for (const slug of ['..', 'a%2Fb', 'bad?', 'a-', 'a'.repeat(65)]) {
      expect(platformToolResource({ name, input: { path: `stravia://skills/${slug}` } })).toBeNull()
    }
  })
})

describe('execution backend cell derivation', () => {
  test('renders provider rows with provider name and isWorker=false', () => {
    expect(
      resolveExecutionBackend({ backend_kind: 'provider', provider_id: 'prov-1', provider_name: 'OpenAI' }),
    ).toEqual({ kind: 'provider', label: 'OpenAI', isWorker: false })
  })

  test('renders worker rows with worker_name · engine_id and falls back cleanly to worker_id', () => {
    expect(
      resolveExecutionBackend({
        backend_kind: 'worker',
        worker_id: 'w-gpu-1',
        worker_name: 'Local GPU',
        engine_id: 'kokoro',
      }),
    ).toEqual({
      kind: 'worker',
      label: 'Local GPU · kokoro',
      workerLabel: 'Local GPU',
      engineId: 'kokoro',
      isWorker: true,
    })

    expect(
      resolveExecutionBackend({ backend_kind: 'worker', worker_id: 'w-gpu-2', worker_name: null, engine_id: null }),
    ).toEqual({ kind: 'worker', label: 'w-gpu-2', workerLabel: 'w-gpu-2', engineId: undefined, isWorker: true })
  })
})

describe('progressive worker filter visibility', () => {
  test('stays hidden when zero workers are registered and no worker filter is active', () => {
    expect(shouldShowWorkerFilter(0, 'all', null)).toBe(false)
    expect(shouldShowWorkerFilter(0, 'all', '')).toBe(false)
  })

  test('appears when registered workers exist, URL carries ?worker=, or an active filter was restored', () => {
    expect(shouldShowWorkerFilter(1, 'all', null)).toBe(true)
    expect(shouldShowWorkerFilter(0, 'all', 'w-gpu-1')).toBe(true)
    expect(shouldShowWorkerFilter(0, 'w-gpu-1', null)).toBe(true)
  })
})

describe('platform tool diagnostics parsing and formatting', () => {
  test('returns null for legacy records without diagnostics so no blank row is rendered', () => {
    expect(parsePlatformToolDiagnostics({ tool_id: 't1', status: 'completed', duration_ms: 420 })).toBeNull()
    expect(parsePlatformToolDiagnostics({ tool_id: 't1', diagnostics: {} })).toBeNull()
    expect(formatPlatformToolDiagnostics(null)).toBeNull()
  })

  test('formats Platform local stage1 HTTP fetch diagnostics in en-US and zh-CN', () => {
    const parsed = parsePlatformToolDiagnostics({
      diagnostics: {
        execution_location: 'platform_local',
        fetch_stage: 'stage1_builtin_http',
        attempts: 1,
        transferred_bytes: 12_288,
      },
    })
    expect(parsed).not.toBeNull()
    expect(formatPlatformToolDiagnostics(parsed, undefined, 'en-US')).toEqual({
      locationLabel: 'Main service',
      locationTone: 'local',
      stageLabel: 'Direct fetch',
      reasonLabel: null,
      attemptsLabel: null,
      bytesLabel: '12 KiB',
    })
    expect(formatPlatformToolDiagnostics(parsed, undefined, 'zh-CN')).toEqual({
      locationLabel: '主服务处理',
      locationTone: 'local',
      stageLabel: '直接抓取',
      reasonLabel: null,
      attemptsLabel: null,
      bytesLabel: '12 KiB',
    })
  })

  test('formats Worker offload diagnostics resolving worker_id via workerNames map', () => {
    const workers = new Map([['w-gpu-1', 'Local GPU']])
    const parsed = parsePlatformToolDiagnostics({
      diagnostics: {
        execution_location: 'worker_offloaded',
        worker_id: 'w-gpu-1',
        fetch_stage: 'stage2_web_provider',
        fallback_reason: 'http_403_upgraded',
        attempts: 2,
      },
    })
    expect(formatPlatformToolDiagnostics(parsed, workers, 'en-US')).toEqual({
      locationLabel: 'Worker · Local GPU',
      locationTone: 'worker',
      stageLabel: 'Web fetch service',
      reasonLabel: 'HTTP 403 escalated',
      attemptsLabel: '2 attempts',
      bytesLabel: null,
    })
    expect(formatPlatformToolDiagnostics(parsed, workers, 'zh-CN')).toEqual({
      locationLabel: '执行节点 · Local GPU',
      locationTone: 'worker',
      stageLabel: '网页抓取服务',
      reasonLabel: 'HTTP 403 升级抓取',
      attemptsLabel: '2 次尝试',
      bytesLabel: null,
    })
  })

  test('formats fallback-to-platform badge for both explicit fallback location and worker_unavailable fallback reason', () => {
    expect(
      formatPlatformToolDiagnostics(
        {
          execution_location: 'fallback_to_platform',
          fetch_stage: 'stage2_web_provider',
          fallback_reason: 'waf_challenge_upgraded',
        },
        undefined,
        'en-US',
      ),
    ).toMatchObject({
      locationLabel: 'Fell back to main service',
      locationTone: 'fallback',
      stageLabel: 'Web fetch service',
      reasonLabel: 'Access verification triggered, switched to fetch service',
    })

    expect(
      formatPlatformToolDiagnostics(
        {
          execution_location: 'local',
          fallback_reason: 'worker_unavailable_fallback_to_local',
          fetch_stage: 'audio_stt_bridge',
        },
        undefined,
        'zh-CN',
      ),
    ).toMatchObject({
      locationLabel: '已回退至主服务',
      locationTone: 'fallback',
      stageLabel: '语音转写桥接',
      reasonLabel: '节点不可用',
    })
  })
})

describe('observation timeline, activities, and event summary worker integration', () => {
  test('summarizes worker attempt start and physical metrics on finish', () => {
    const startSummary = observationEventSummary(
      event(1, 'target_attempt_started', {
        attempt_id: 'a1',
        backend_kind: 'worker',
        worker_id: 'w-gpu-1',
        worker_name: 'Local GPU',
        engine_id: 'kokoro',
        upstream_model: 'af_heart',
      }),
    )
    expect(startSummary.facts).toContainEqual({ label: m.observation_execution_backend(), value: 'Local GPU · kokoro' })

    const finishSummary = observationEventSummary(
      event(2, 'target_attempt_finished', {
        attempt_id: 'a1',
        status: 'completed',
        duration_ms: 1_200,
        usage: { input_characters: 48_200, audio_duration_ms: 204_000 },
      }),
    )
    expect(finishSummary.facts.map((fact) => fact.label)).toContain(m.stats_input_characters())
    expect(finishSummary.facts.map((fact) => fact.label)).toContain(m.stats_audio_duration())
  })

  test('marks worker upstream in runMetrics and attaches platform tool diagnostics onto tool activities', () => {
    const run: RunDetail = {
      id: 'run-1',
      parent_run_id: null,
      generation_node_id: null,
      generation_parent_id: null,
      route_id: 'tts-local',
      model_display_name: 'Local TTS',
      status: 'completed',
      terminal_reason: null,
      user_interrupted: false,
      ingress_protocol: 'openai',
      client_output_committed: true,
      started_at: 1000,
      finished_at: 2500,
      delivery_completed_at: 2500,
      debug_enabled: false,
      usage: {
        input_tokens: null,
        output_tokens: null,
        cache_read_tokens: null,
        cache_write_tokens: null,
        reasoning_tokens: null,
        input_characters: 48_200,
        audio_duration_ms: 204_000,
      },
      events: [
        event(1, 'target_attempt_started', {
          attempt_id: 'a1',
          backend_kind: 'worker',
          worker_id: 'w-gpu-1',
          worker_name: 'Local GPU',
          engine_id: 'kokoro',
          upstream_model: 'af_heart',
        }),
        event(2, 'target_attempt_finished', { attempt_id: 'a1', status: 'completed', duration_ms: 1400 }),
        event(3, 'platform_tool_started', {
          tool_id: 'tool-1',
          name: 'web_fetch',
          input: { url: 'https://example.com' },
        }),
        event(4, 'platform_tool_finished', {
          tool_id: 'tool-1',
          status: 'completed',
          content: 'ok',
          diagnostics: {
            execution_location: 'worker_offloaded',
            worker_id: 'w-gpu-1',
            fetch_stage: 'stage2_web_provider',
            fallback_reason: 'http_403_upgraded',
          },
        }),
      ],
      trace: null,
    }

    const metrics = runMetrics(run)
    expect(metrics.upstream).toEqual([{ model: 'af_heart', provider: 'Local GPU · kokoro', isWorker: true }])

    const detail: InteractionDetail = {
      interaction: {
        context_events: [],
        id: 'int-1',
        root_id: 'int-1',
        parent_interaction_id: null,
        generation_root_id: null,
        first_route_id: 'tts-local',
        first_model_display_name: 'Local TTS',
        status: 'completed',
        started_at: 1000,
        last_active_at: 2500,
        last_event_sequence: 4,
        debug_status: 'off',
        failed_request: false,
        client_output_delivered: true,
        observation_gap: false,
        matched: true,
        usage: {
          input_tokens: null,
          output_tokens: null,
          cache_read_tokens: null,
          cache_write_tokens: null,
          reasoning_tokens: null,
          input_characters: 48_200,
          audio_duration_ms: 204_000,
        },
        input: { raw_len: 0, refs: [] },
        output: { raw_len: 0, refs: [] },
      },
      input_text: '',
      output_text: '',
      root: { id: 'int-1', last_active_at: 2500, interactions: [] },
      runs: [run],
      older_events_cursor: null,
      snapshot_sequence: 4,
    }
    const activities = observationConversationActivities(detail).get('assistant:run-1') ?? []
    expect(activities).toHaveLength(1)
    expect(activities[0].kind).toBe('tool')
    if (activities[0].kind === 'tool') {
      expect(activities[0].diagnostics?.execution_location).toBe('worker_offloaded')
      expect(activities[0].diagnostics?.fallback_reason).toBe('http_403_upgraded')
    }
  })

  test('passes worker query parameter through ObservationWorkspaceController across tabs and clears cleanly', async () => {
    const forestQueries: ForestQuery[] = []
    const upstreamQueries: ForestQuery[] = []
    const api: ObservationWorkspaceApi = {
      forest: (query) => {
        forestQueries.push(query)
        return Promise.resolve({
          anchor_at: 1_700_000_000_000,
          window_index: 0,
          window_start: 1_699_999_400_000,
          window_end: 1_700_000_000_000,
          roots: [],
          root_total: 0,
          next_cursor: null,
          snapshot_sequence: 1,
        })
      },
      changes: () => Promise.resolve({ snapshot_sequence: 1, root_total: 0, reset_required: false, changes: [] }),
      clientErrors: () => Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 1 }),
      upstreamErrors: (query) => {
        upstreamQueries.push(query)
        return Promise.resolve({ items: [], total: 0, next_cursor: null, snapshot_sequence: 1 })
      },
      interaction: () => Promise.reject(new Error('unused')),
      interactionEvents: () => Promise.reject(new Error('unused')),
      clientError: () => Promise.reject(new Error('unused')),
      upstreamError: () => Promise.reject(new Error('unused')),
    }
    let latestSnapshot: { workerFilter: string; activeFilterCount: number } | undefined
    const controller = new ObservationWorkspaceController({
      api,
      subscribe: () => ({ close() {}, setCursor() {} }),
      subscribeLive: () => ({ close() {}, setCursor() {} }),
      hooks: { focusLatest() {}, focusNode() {}, fitAfterAllLoaded() {}, onError() {} },
      onSnapshot: (snap) => {
        latestSnapshot = { workerFilter: snap.workerFilter, activeFilterCount: snap.activeFilterCount }
      },
      now: () => 1_700_000_000_000,
    })

    controller.restoreState({ workerFilter: 'w-gpu-1', minRunStop: 0 })
    await controller.start()
    expect(forestQueries.at(-1)?.worker).toBe('w-gpu-1')
    expect(forestQueries.at(-1)?.min_runs).toBeUndefined()
    expect(latestSnapshot).toEqual({ workerFilter: 'w-gpu-1', activeFilterCount: 1 })

    await controller.tabChanged('upstream-errors')
    expect(upstreamQueries.at(-1)?.worker).toBe('w-gpu-1')

    await controller.applyFilters(clearedObservationFilters())
    expect(upstreamQueries.at(-1)?.worker).toBeUndefined()
    expect(latestSnapshot).toEqual({ workerFilter: 'all', activeFilterCount: 0 })
    controller.dispose()
  })
})
