import { describe, expect, test } from 'bun:test'
import {
  observationConversationBlocks,
  observationConversationMessages,
  observationOutputPreview,
} from '../src/lib/observation-conversation'
import { mergeObservationRuns, retainLiveBlocks, withoutCommittedBlocks } from '../src/lib/observation-state'
import type { InteractionDetail, LiveContentBlock, ObservationEvent, RunDetail } from '../src/lib/types/observation'

const usage = {
  input_tokens: null,
  output_tokens: null,
  cache_read_tokens: null,
  cache_write_tokens: null,
  reasoning_tokens: null,
}
function event(runId: string, sequence: number, kind: string, payload: unknown): ObservationEvent {
  return {
    sequence,
    occurred_at: sequence,
    interaction_id: 'interaction',
    run_id: runId,
    rejection_id: null,
    kind,
    payload,
  }
}
function run(id: string, startedAt: number, events: ObservationEvent[]): RunDetail {
  return {
    id,
    parent_run_id: null,
    generation_node_id: null,
    generation_parent_id: null,
    route_id: 'model',
    model_display_name: 'Model',
    ingress_protocol: 'openai',
    status: 'completed',
    terminal_reason: 'completed',
    user_interrupted: false,
    debug_enabled: true,
    client_output_committed: true,
    started_at: startedAt,
    finished_at: startedAt + 1,
    delivery_completed_at: startedAt + 1,
    usage,
    events,
    trace: null,
  }
}
function detail(runs: RunDetail[], tail = ''): InteractionDetail {
  const interaction = {
    id: 'interaction',
    root_id: 'root',
    parent_interaction_id: null,
    generation_root_id: null,
    first_route_id: 'model',
    first_model_display_name: 'Model',
    status: 'completed',
    started_at: 0,
    last_active_at: 10,
    input: { refs: [], raw_len: 0 },
    output: { refs: [], raw_len: 0 },
    failed_request: false,
    client_output_delivered: tail !== '',
    usage,
    debug_status: 'complete',
    observation_gap: false,
    matched: true,
    last_event_sequence: 10,
    context_events: [],
  }
  return {
    interaction,
    input_text: 'Actual user question',
    output_text: tail,
    root: { id: 'root', last_active_at: 10, interactions: [interaction] },
    runs,
    snapshot_sequence: 10,
    older_events_cursor: null,
  }
}

describe('observation conversation', () => {
  test('a clipped live block replaces the preceding preview without shifting the suffix offset', () => {
    const current = detail([run('first', 1, [event('first', 1, 'client_visible_content', { text: 'X' })])])
    const suffix = 'a'.repeat(4095)
    const block: LiveContentBlock = {
      block_id: 'live',
      interaction_id: 'interaction',
      run_id: 'first',
      kind: 'client_visible_content_delta',
      model_turn_id: 'turn',
      attempt_id: 'attempt',
      occurred_at: 2,
      receive_order: 2,
      revision: 1,
      text: `😀${suffix}`,
    }
    expect(observationOutputPreview(current, [block])).toEqual({ text: suffix, start: 3 })
  })

  test('rendered blocks retain first reception order when canonical text closes after tools', () => {
    const tool = event('first', 2, 'platform_tool_started', {
      tool_id: 'search',
      name: 'Search',
      receive_order: 3,
      first_received_at: 1,
    })
    const finished = event('first', 3, 'platform_tool_finished', {
      tool_id: 'search',
      status: 'completed',
      content: 'result',
      receive_order: 4,
    })
    const current = detail([run('first', 1, [tool, finished])])
    const thought: LiveContentBlock = {
      block_id: 'thought',
      interaction_id: 'interaction',
      run_id: 'first',
      kind: 'model_thinking_delta',
      model_turn_id: 'turn',
      attempt_id: 'attempt',
      occurred_at: 1,
      receive_order: 1,
      revision: 1,
      text: 'Reasoning',
    }
    const before: LiveContentBlock = {
      ...thought,
      block_id: 'before',
      kind: 'client_visible_content_delta',
      receive_order: 2,
      text: 'Before',
    }
    const after: LiveContentBlock = { ...before, block_id: 'after', receive_order: 5, text: 'After' }
    const live = observationConversationBlocks(current, [thought, before, after]).get('assistant:first')!
    const durable = detail([
      run('first', 1, [
        tool,
        finished,
        event('first', 4, 'client_visible_content', { block_id: 'after', text: 'After', receive_order: 5 }),
        event('first', 5, 'client_visible_content', { block_id: 'before', text: 'Before', receive_order: 2 }),
        event('first', 6, 'model_thinking', { block_id: 'thought', text: 'Reasoning', receive_order: 1 }),
        event('first', 7, 'client_visible_content', {
          block_id: 'marker',
          text: '<!--history marker-->',
          receive_order: 6,
        }),
      ]),
    ])
    const refreshed = observationConversationBlocks(durable, [thought, before, after]).get('assistant:first')!
    const visible = (items: typeof live) => items.map((item) => (item.kind === 'tool' ? item.name : item.text))
    expect(visible(live)).toEqual(['Reasoning', 'Before', 'Search', 'After'])
    expect(visible(refreshed)).toEqual(visible(live))
    expect(refreshed.find((item) => item.kind === 'tool')?.results.map((result) => result.content)).toEqual(['result'])
  })

  test('a client tool call stays one block and gains its result in place when a later run returns it', () => {
    const handoff = event('root', 2, 'client_tool_handoff', { tool_id: 'read', name: 'Read', input: { path: 'a' } })
    const waiting = { ...run('root', 1, [handoff]), status: 'waiting_client' }
    const before = observationConversationBlocks(detail([waiting])).get('assistant:root')!
    expect(before).toMatchObject([{ kind: 'tool', status: 'waiting', live: true, results: [] }])

    const child = {
      ...run('child', 3, [event('child', 4, 'client_tool_result', { results: [{ tool_id: 'read', content: 'ok' }] })]),
      parent_run_id: 'root',
    }
    const blocks = observationConversationBlocks(detail([{ ...waiting, status: 'completed' }, child]))
    expect(blocks.get('assistant:root')).toMatchObject([
      { kind: 'tool', id: before[0].id, status: 'returned', live: false, results: [{ content: 'ok' }] },
    ])
    expect(blocks.get('assistant:child') ?? []).toEqual([])
  })

  test('prepending and replaying overlapping event pages preserves causal text and existing messages', () => {
    const first = run('first', 1, [event('first', 2, 'client_visible_content', { text: 'Unchanged' })])
    const latest = run('latest', 2, [event('latest', 5, 'client_visible_content', { text: 'B' })])
    const current = detail([first, latest])
    const before = observationConversationMessages(current)
    const older = { ...latest, events: [event('latest', 4, 'client_visible_content', { text: 'A' }), latest.events[0]] }
    const merged = mergeObservationRuns(current.runs, [older], true)
    const replay = mergeObservationRuns(merged, [older], true)
    const after = observationConversationMessages({ ...current, runs: replay }, [], before)
    expect(after.map((message) => message.text)).toEqual(['Actual user question', 'Unchanged', 'AB'])
    expect(after[1]).toBe(before[1])
    expect(replay[0]).toBe(first)
    expect(replay[1]).toBe(merged[1])
  })

  test('live blocks extend one Markdown message and commit removes only the matching overlay', () => {
    const current = detail([run('first', 1, [event('first', 1, 'client_visible_content', { text: '| A | B |\\n' })])])
    const block: LiveContentBlock = {
      block_id: 'block-a',
      interaction_id: 'interaction',
      run_id: 'first',
      kind: 'client_visible_content_delta',
      model_turn_id: 'turn',
      attempt_id: 'attempt',
      occurred_at: 2,
      revision: 1,
      text: '|---|---|\\n| one | two |',
    }
    const live = observationConversationMessages(current, [block])
    expect(live[1].text).toBe('| A | B |\\n|---|---|\\n| one | two |')
    expect(live[1].unsaved).toBe(true)
    const committed = {
      ...current,
      runs: mergeObservationRuns(current.runs, [
        {
          ...current.runs[0],
          events: [
            event('first', 2, 'client_visible_content', {
              text: block.text,
              block_id: block.block_id,
              parts: [{ type: 'text', text: block.text }],
              item: 'text:1',
              complete: false,
            }),
          ],
        },
      ]),
    }
    expect(observationConversationMessages(committed, [block], live)[1].text).toBe(live[1].text)
    expect(observationConversationMessages(committed, [block], live)[1].unsaved).toBe(false)
    const after = observationConversationMessages(committed, withoutCommittedBlocks([block], committed), live)
    expect(after[1].text).toBe(live[1].text)
    expect(after[1].unsaved).toBe(false)
    expect(observationConversationMessages(current, [])[1].text).toBe('| A | B |\\n')
  })

  test('a bounded latest page never substitutes the full interaction tail', () => {
    const current = { ...detail([run('latest', 2, [])], 'Unloaded historical output'), older_events_cursor: 50 }
    expect(observationConversationMessages(current).map(({ role, text }) => ({ role, text }))).toEqual([
      { role: 'assistant', text: '' },
    ])
  })

  test('selected live memory excludes other interactions and keeps the newest received content bounded', () => {
    const blocks: LiveContentBlock[] = Array.from({ length: 100 }, (_, index) => ({
      block_id: String(index),
      interaction_id: index % 2 === 0 ? 'selected' : 'other',
      run_id: String(index),
      kind: 'client_visible_content_delta',
      model_turn_id: null,
      attempt_id: null,
      occurred_at: index,
      revision: 1,
      text: 'x'.repeat(131_072),
    }))
    const retained = retainLiveBlocks(blocks, 'selected')
    expect(retained.every((block) => block.interaction_id === 'selected')).toBe(true)
    expect(retained.at(-1)).toBe(blocks[98])
    expect(retained).not.toContain(blocks[0])
    expect(retained.reduce((bytes, block) => bytes + block.text.length * 2, 0)).toBeLessThanOrEqual(8 * 1024 * 1024)
    expect(retainLiveBlocks(blocks)).toEqual([])
  })
  test('shows the user once and orders delivered text without exposing tool or checkpoint payloads', () => {
    const messages = observationConversationMessages(
      detail(
        [
          run('child', 2, [event('child', 8, 'client_visible_content', { text: 'Second response' })]),
          run('first', 1, [
            event('first', 4, 'client_visible_content', { text: ' world' }),
            event('first', 3, 'checkpoint', { text: 'private system prompt' }),
            event('first', 2, 'client_visible_content', { text: 'Hello' }),
            event('first', 5, 'platform_tool_finished', { text: 'private tool result' }),
            event('other-run', 6, 'client_visible_content', { text: 'unrelated response' }),
            event('first', 7, 'client_visible_content', { text: { raw: 'not display text' } }),
          ]),
        ],
        'Second response',
      ),
    )
    expect(messages.map(({ role, text }) => ({ role, text }))).toEqual([
      { role: 'user', text: 'Actual user question' },
      { role: 'assistant', text: 'Hello world' },
      { role: 'assistant', text: 'Second response' },
    ])
  })

  test('places each recorded run input before its response without inventing tool-run users', () => {
    const current = detail([
      run('root-run', 1, [
        event('root-run', 1, 'run_admitted', { has_new_user: true }),
        event('root-run', 2, 'user_input_recorded', { kind: 'user_input_recorded', text: 'Actual user question' }),
        event('root-run', 3, 'client_visible_content', { text: 'First response' }),
      ]),
      run('tool-continuation', 2, [
        event('tool-continuation', 4, 'run_admitted', { has_new_user: false }),
        event('tool-continuation', 5, 'user_input_recorded', { kind: 'user_input_recorded' }),
        event('tool-continuation', 6, 'client_visible_content', { text: 'Tool continuation' }),
      ]),
      run('pending-tool-result-with-user', 3, [
        event('pending-tool-result-with-user', 7, 'run_admitted', {
          has_new_user: true,
          grouping_reason: 'pending_tool_result',
        }),
        event('pending-tool-result-with-user', 8, 'user_input_recorded', {
          kind: 'user_input_recorded',
          text: 'Actual user question',
        }),
        event('pending-tool-result-with-user', 9, 'client_visible_content', { text: 'Follow-up response' }),
      ]),
    ])
    const messages = observationConversationMessages(current)
    expect(messages.map(({ role, text }) => ({ role, text }))).toEqual([
      { role: 'user', text: 'Actual user question' },
      { role: 'assistant', text: 'First response' },
      { role: 'assistant', text: 'Tool continuation' },
      { role: 'user', text: 'Actual user question' },
      { role: 'assistant', text: 'Follow-up response' },
    ])
    const replayed = observationConversationMessages(current, [], messages)
    expect(replayed.every((message, index) => message === messages[index])).toBe(true)
  })

  test('hides the first input until the older events it precedes are loaded', () => {
    const loaded = detail([
      run('root-run', 1, [event('root-run', 3, 'client_visible_content', { text: 'First response' })]),
      run('follow-up', 2, [
        event('follow-up', 4, 'user_input_recorded', { kind: 'user_input_recorded', text: 'Visible follow-up' }),
        event('follow-up', 5, 'client_visible_content', { text: 'Follow-up response' }),
      ]),
    ])
    const paged = { ...loaded, older_events_cursor: 3 }
    expect(observationConversationMessages(paged).map(({ role, text }) => ({ role, text }))).toEqual([
      { role: 'assistant', text: 'First response' },
      { role: 'user', text: 'Visible follow-up' },
      { role: 'assistant', text: 'Follow-up response' },
    ])
    expect(observationConversationMessages(loaded).map(({ role, text }) => ({ role, text }))).toEqual([
      { role: 'user', text: 'Actual user question' },
      { role: 'assistant', text: 'First response' },
      { role: 'user', text: 'Visible follow-up' },
      { role: 'assistant', text: 'Follow-up response' },
    ])
  })

  test('does not substitute the retained tail for runs without text events', () => {
    const messages = observationConversationMessages(
      detail([run('first', 1, []), run('child', 2, [])], 'Retained ending'),
    )
    expect(messages.filter((message) => message.role === 'assistant').map((message) => message.text)).toEqual(['', ''])
    const current = observationConversationMessages(
      detail(
        [
          run('first', 1, [event('first', 2, 'client_visible_content', { text: 'Actual response' })]),
          run('child', 2, []),
        ],
        'Retained ending',
      ),
    )
    expect(current.filter((message) => message.role === 'assistant').map((message) => message.text)).toEqual([
      'Actual response',
      '',
    ])
  })

  test('keeps missing historical input and retained tail empty', () => {
    const historical = detail([], 'Only the preserved ending')
    historical.input_text = ''
    const messages = observationConversationMessages(historical)
    expect(messages.map(({ role, text }) => ({ role, text }))).toEqual([
      { role: 'user', text: '' },
      { role: 'assistant', text: '' },
    ])
  })
})
