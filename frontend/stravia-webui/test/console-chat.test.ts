import { describe, expect, test } from 'bun:test'
import { rejects } from 'node:assert/strict'
import {
  ConsoleChatController,
  consoleAssistantContent,
  consoleAssistantBlocks,
  consoleReasoningActivities,
  consoleVisibleText,
} from '../src/lib/console-chat'
import type {
  ConsoleAdminCatalog,
  ConsoleApiKey,
  ConsoleChatBlocker,
  ConsoleChatControllerOptions,
  ConsoleChatPreferences,
  ConsoleChatSnapshot,
  ConsoleConversation,
  ConsoleOutputBlock,
  ConsoleResponsesEvent,
  ConsoleResponsesRequest,
  ConversationStore,
  ResponsesTransport,
} from '../src/lib/console-chat-types'
import type { Route } from '../src/lib/types'

function blockText(block: ConsoleOutputBlock): string {
  return block.kind === 'platform-activity' ? block.toolName : block.text
}

test('console rendered output preserves interleaved item order and hides empty history markers', () => {
  const message = {
    id: 'ordered',
    role: 'assistant' as const,
    status: 'completed' as const,
    routeId: 'route',
    thinkingLevel: 'default' as const,
    createdAt: '2026-01-01T00:00:00Z',
    outputItems: [
      { id: 'r1', type: 'reasoning', summary: [{ text: 'Thought one' }] },
      { id: 'm1', type: 'message', content: [{ text: 'Text one' }] },
      { id: 'r2', type: 'reasoning', summary: [{ text: 'Thought two' }] },
      { id: 'marker', type: 'message', content: [{ text: '<!--history marker-->' }] },
      { id: 'm2', type: 'message', content: [{ text: 'Text two' }] },
    ],
  }
  const blocks = consoleAssistantBlocks(message)
  expect(blocks.map(blockText)).toEqual(['Thought one', 'Text one', 'Thought two', 'Text two'])
  expect(
    consoleAssistantBlocks({ ...message, status: 'stopped', partialBlocks: blocks, outputItems: [] }).map(blockText),
  ).toEqual(blocks.map(blockText))
})

test('console renders structured platform tool activity directly from stravia_activity metadata', () => {
  const message = {
    id: 'a-platform',
    role: 'assistant' as const,
    status: 'completed' as const,
    routeId: 'route',
    thinkingLevel: 'default' as const,
    createdAt: '2026-01-01T00:00:00Z',
    outputItems: [
      {
        id: 'rs_stravia_act-1',
        type: 'reasoning',
        summary: [{ type: 'summary_text', text: '[Stravia · WebSearch] 搜索 Rust 1.88 发布说明' }],
        stravia_activity: {
          activity_id: 'act-1',
          tool_name: 'WebSearch',
          title: '搜索 Rust 1.88 发布说明',
          kind: 'web_search',
          status: 'completed',
          steps: [{ phase: 'searching', message: 'rust 1.88 release' }],
          result: {
            kind: 'web_search',
            query: 'rust 1.88 release',
            sources: [{ url: 'https://blog.rust-lang.org/', title: 'Rust Blog' }],
          },
          elapsed_ms: 420,
        },
      },
      { id: 'm1', type: 'message', content: [{ text: 'Final answer' }] },
    ],
  }
  const blocks = consoleAssistantBlocks(message)
  expect(blocks).toHaveLength(2)
  expect(blocks[0]).toMatchObject({
    kind: 'platform-activity',
    activityId: 'act-1',
    toolName: 'WebSearch',
    activityKind: 'web_search',
    status: 'completed',
    elapsedMs: 420,
    result: {
      kind: 'web_search',
      query: 'rust 1.88 release',
      sources: [{ url: 'https://blog.rust-lang.org/', title: 'Rust Blog' }],
    },
  })
  expect(consoleAssistantContent(message).thinking).toBe('')
  expect(blocks[1]).toMatchObject({ kind: 'text', text: 'Final answer' })
})

test('console streaming and saved response expose the same interleaved blocks', async () => {
  const snapshots: string[][] = []
  const output = [
    { type: 'reasoning', id: 'r1', summary: [{ text: 'First thought' }] },
    { type: 'message', id: 'm1', content: [{ type: 'output_text', text: 'First text' }] },
    { type: 'reasoning', id: 'r2', summary: [{ text: 'Second thought' }] },
    { type: 'message', id: 'm2', content: [{ type: 'output_text', text: 'Second text' }] },
  ]
  const h = harness({
    onSnapshot: (snapshot) => {
      for (const generation of Object.values(snapshot.generations))
        snapshots.push((generation.blocks ?? []).map(blockText))
    },
    script: function* () {
      yield { type: 'response.reasoning_summary_text.delta', output_index: 0, item_id: 'r1', delta: 'First thought' }
      yield { type: 'response.output_text.delta', output_index: 1, delta: 'First text' }
      yield { type: 'response.reasoning_summary_text.delta', output_index: 2, item_id: 'r2', delta: 'Second thought' }
      yield { type: 'response.output_text.delta', output_index: 3, delta: 'Second text' }
      yield complete('', { output })
    },
  })
  await h.controller.start()
  await h.controller.send('Order')
  const expected = ['First thought', 'First text', 'Second thought', 'Second text']
  expect(snapshots).toContainEqual(expected)
  const answer = h.controller.snapshot.currentConversation!.messages[1]
  if (answer.role !== 'assistant') throw new Error('Expected assistant')
  expect(consoleAssistantBlocks(answer).map(blockText)).toEqual(expected)
})

function key(id = 'key-a', overrides: Partial<ConsoleApiKey> = {}): ConsoleApiKey {
  return {
    id,
    name: id,
    project_id: 'default',
    ownership: 'personal',
    owner_user_id: 'chat-owner',
    key_preview: '••••••••',
    is_enabled: true,
    expires_at: null,
    rpm_limit: null,
    transparent_injection_enabled: false,
    history_recall_enabled: false,
    created_at: '',
    updated_at: '',
    ...overrides,
  }
}
function model(id = 'route-a', overrides: Partial<Route> = {}): Route {
  return {
    id,
    purpose: 'inference',
    web_search_bound: false,
    model_id: id === 'route-a' ? 'model-a' : 'model-b',
    balance: 'traffic_equalization',
    target_provider: 'provider',
    target_model: null,
    is_enabled: true,
    created_at: '',
    supported_thinking_levels: ['off', 'low', 'high'],
    supports_remote_compaction: false,
    targets: [
      {
        id: 'target',
        backend_kind: 'provider',
        purpose_mismatch: false,
        route_purposes: ['inference'],
        model_id: id,
        provider_id: 'provider',
        model: 'upstream',
        enabled: true,
        priority: 0,
        first_token_timeout_ms: 30_000,
        target_retry_budget: 0,
        target_cooldown_ms: 0,
        created_at: '',
        thinking_level_map: [],
      },
    ],
    ...overrides,
  }
}
function complete(text = 'Answer', extra = {}): ConsoleResponsesEvent {
  return {
    type: 'response.completed',
    response: {
      status: 'completed',
      output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text }] }],
      ...extra,
    },
  }
}
function deferred<T>() {
  return Promise.withResolvers<T>()
}
class MemoryStore implements ConversationStore {
  conversations: ConsoleConversation[] = []
  preferences: ConsoleChatPreferences = {}
  failure: Error | null = null
  gate?: Promise<void>
  load(projectId: string) {
    return Promise.resolve(
      structuredClone({
        conversations: this.conversations.filter((c) => c.projectId === projectId),
        preferences: this.preferences,
      }),
    )
  }
  async saveConversation(conversation: ConsoleConversation) {
    if (this.gate) await this.gate
    if (this.failure) throw this.failure
    this.conversations = [
      ...this.conversations.filter((item) => item.id !== conversation.id),
      structuredClone(conversation),
    ]
  }
  savePreferences(preferences: ConsoleChatPreferences) {
    this.preferences = structuredClone(preferences)
    return Promise.resolve()
  }
  deleteConversation(id: string) {
    this.conversations = this.conversations.filter((item) => item.id !== id)
    return Promise.resolve()
  }
  clearConversations() {
    this.conversations = []
    return Promise.resolve()
  }
}
function harness(
  options: {
    keys?: ConsoleApiKey[]
    models?: Route[]
    store?: MemoryStore
    projectId?: string
    generateTitle?: ConsoleChatControllerOptions['generateTitle']
    onSnapshot?: (snapshot: ConsoleChatSnapshot) => void
    script?: (
      signal: AbortSignal,
      index: number,
    ) => AsyncIterable<ConsoleResponsesEvent> | Iterable<ConsoleResponsesEvent>
  } = {},
) {
  const store = options.store ?? new MemoryStore()
  const state = { apiKeys: options.keys ?? [key()], models: options.models ?? [model()] }
  const requests: { apiKey: string; request: ConsoleResponsesRequest; signal: AbortSignal }[] = []
  let clock = Date.parse('2026-01-01T00:00:00Z')
  let id = 0
  let catalogFailure: Error | null = null
  const catalog: ConsoleAdminCatalog = {
    read() {
      return catalogFailure ? Promise.reject(catalogFailure) : Promise.resolve(structuredClone(state))
    },
    revealKey() {
      return Promise.resolve('ephemeral-secret')
    },
  }
  const transport: ResponsesTransport = {
    async *stream(input) {
      const index = requests.length
      requests.push(input)
      if (options.script) yield* options.script(input.signal, index)
      else yield complete()
    },
  }
  const controller = new ConsoleChatController({
    projectId: options.projectId ?? 'default',
    store,
    catalog,
    transport,
    generateTitle: options.generateTitle,
    now: () => clock,
    createId: () => `id-${++id}`,
    onSnapshot: options.onSnapshot,
  })
  return {
    controller,
    store,
    state,
    requests,
    advance: () => {
      clock += 1000
    },
    failCatalog: (error: Error) => {
      catalogFailure = error
    },
  }
}

describe('selection and onboarding', () => {
  test('only inference is selectable, including when a remembered choice is an image route', async () => {
    const store = new MemoryStore()
    store.preferences = { apiKeyId: 'key-a', modelId: 'image-route' }
    const h = harness({
      store,
      models: [
        model('route-a', { supports_image_input: true }),
        model('image-route', { purpose: 'image_generation' }),
        model('search-route', { purpose: 'web_search' }),
        model('unknown-route', { purpose: null }),
      ],
    })
    await h.controller.start()
    expect(h.controller.snapshot.modelCandidates.map((candidate) => candidate.id)).toEqual(['route-a'])
    expect(h.controller.snapshot.selectedModelId).toBe('route-a')
    expect(h.controller.snapshot.modelSupportsImages).toBe(true)
    h.controller.selectModel('image-route')
    expect(await h.controller.send('Cannot send to image output')).toBe(false)
    expect(h.requests).toEqual([])
    h.controller.selectModel('route-a')
    expect(await h.controller.send('Text response')).toBe(true)
    expect(h.requests[0].request.model).toBe('model-a')
  })
  test('a moved identity cannot take a conversation, even when the same key becomes eligible elsewhere', async () => {
    const original = harness()
    await original.controller.start()
    await original.controller.send('Only for the original project')
    const id = original.controller.snapshot.currentConversationId!
    original.state.apiKeys = []
    await original.controller.refreshCatalog()
    expect(await original.controller.send('Do not continue')).toBe(false)
    expect(original.controller.findConversations('original project').map((item) => item.id)).toEqual([id])
    const moved = harness({ projectId: 'other', store: original.store, keys: [key('key-a', { project_id: 'other' })] })
    await moved.controller.start()
    moved.controller.openConversation(id)
    expect(moved.controller.snapshot.missingConversation).toBe(true)
    expect(moved.controller.findConversations('original project')).toEqual([])
    expect(await moved.controller.send('Do not continue')).toBe(false)
  })
  test('a catalog without inference requires an inference model before requesting a Key', async () => {
    const h = harness({
      keys: [],
      models: [model('image-route', { purpose: 'image_generation' }), model('unknown', { purpose: null })],
    })
    await h.controller.start()
    expect(h.controller.snapshot.blocker).toBe('no-models')
    expect(h.controller.snapshot.modelCandidates).toEqual([])
    expect(await h.controller.send('No text model')).toBe(false)
    expect(h.requests).toEqual([])
  })
  test('a persisted conversation cannot retry a route converted to image generation', async () => {
    const original = harness({
      models: [model('route-a'), model('route-b')],
      script: () => [
        { type: 'response.failed', response: { status: 'failed', error: { message: 'Synthetic failure' } } },
      ],
    })
    await original.controller.start()
    original.controller.selectModel('route-a')
    await original.controller.send('Original question')
    const id = original.controller.snapshot.currentConversationId!
    const restored = harness({
      store: original.store,
      models: [model('route-a', { purpose: 'image_generation' }), model('route-b')],
    })
    await restored.controller.start()
    restored.controller.openConversation(id)
    expect(restored.controller.snapshot.selectedModelId).toBe('route-b')
    expect(restored.controller.snapshot.retryModelAvailable).toBe(false)
    await restored.controller.retry()
    expect(restored.requests).toEqual([])
    await restored.controller.regenerate()
    expect(restored.requests[0].request.model).toBe('model-b')
    expect(restored.requests[0].request.input).toEqual([{ role: 'user', content: 'Original question' }])
  })
  test('disabled and expired identities are excluded and block sending when no valid keys remain', async () => {
    const h = harness({
      keys: [key('disabled', { is_enabled: false }), key('expired', { expires_at: '2025-12-31 23:59:59' })],
      models: [model(), model('route-b', { is_enabled: false })],
    })
    await h.controller.start()
    expect(h.controller.snapshot.keyCandidates).toEqual([])
    expect(h.controller.snapshot.selectedKeyId).toBeNull()
    expect(h.controller.snapshot.blocker).toBe('unavailable-keys')
    await h.controller.send('Cannot send yet')
    expect(h.requests).toEqual([])
  })
  test('remembered IDs must remain valid, unique candidates select, ambiguous candidates wait', async () => {
    const store = new MemoryStore()
    store.preferences = { apiKeyId: 'gone', modelId: 'gone' }
    const h = harness({ store, keys: [key(), key('key-b')], models: [model(), model('route-b')] })
    await h.controller.start()
    expect(h.controller.snapshot.selectedKeyId).toBeNull()
    h.controller.selectKey('key-a')
    expect(h.controller.snapshot.selectedModelId).toBeNull()
    h.controller.selectModel('route-b')
    await h.controller.send('hello')
    const reloaded = harness({ store, keys: h.state.apiKeys, models: h.state.models })
    await reloaded.controller.start()
    expect(reloaded.controller.snapshot.selectedKeyId).toBe('key-a')
    expect(reloaded.controller.snapshot.selectedModelId).toBe('route-b')
  })
  const blockers: [Parameters<typeof harness>[0], ConsoleChatBlocker][] = [
    [{ models: [], keys: [] }, 'no-models'],
    [{ models: [model('route-a', { is_enabled: false })], keys: [] }, 'disabled-models'],
    [{ keys: [] }, 'no-keys'],
    [{ keys: [key('disabled', { is_enabled: false })] }, 'unavailable-keys'],
  ]
  test.each(blockers)('configuration checks are ordered %#', async (options, blocker) => {
    const h = harness(options)
    await h.controller.start()
    expect(h.controller.snapshot.blocker).toBe(blocker)
    await h.controller.send('blocked')
    expect(h.requests.length).toBe(0)
  })
})

describe('request and presentation', () => {
  test.each([
    [96_000, 200_000, 96_000],
    [393_216, 272_000, 272_000],
    [262_144, 262_000, 262_000],
    [null, 8192, 8192],
    [0, 128_000, 64_000],
    [null, null, 64_000],
  ] as const)('output %s with window %s resolves to %s', async (output, context, expected) => {
    const h = harness({ models: [model('route-a', { max_output_tokens: output, context_window: context })] })
    await h.controller.start()
    await h.controller.send('Question')
    await h.controller.regenerate()
    expect(h.requests.map(({ request }) => request.max_output_tokens)).toEqual([expected, expected])
  })
  test('original image inputs survive refresh, full replay and regeneration under the same Key', async () => {
    const images = [
      { id: 'png', name: 'screen.png', mediaType: 'image/png' as const, dataUrl: 'data:image/png;base64,aGVsbG8=' },
      {
        id: 'webp',
        name: 'diagram.webp',
        mediaType: 'image/webp' as const,
        dataUrl: 'data:image/webp;base64,d29ybGQ=',
      },
    ]
    const h = harness({ models: [model('route-a', { supports_image_input: true })] })
    await h.controller.start()
    expect(await h.controller.send('Look at these', images)).toBe(true)
    const userInput = {
      role: 'user',
      content: [
        { type: 'input_text', text: 'Look at these' },
        { type: 'input_image', image_url: images[0].dataUrl },
        { type: 'input_image', image_url: images[1].dataUrl },
      ],
    }
    expect(h.requests[0].request.input).toEqual([userInput])
    const id = h.controller.snapshot.currentConversationId!
    const refreshed = harness({ store: h.store, models: h.state.models })
    await refreshed.controller.start()
    refreshed.controller.openConversation(id)
    expect(refreshed.controller.snapshot.historyHasImages).toBe(true)
    expect(refreshed.controller.snapshot.currentConversation!.messages[0]).toMatchObject({ images })
    await refreshed.controller.send('Continue')
    expect(refreshed.requests[0].request.input[0]).toEqual(userInput)
    await refreshed.controller.regenerate()
    expect(refreshed.requests[1].request.input[0]).toEqual(userInput)
    expect(refreshed.controller.snapshot.currentConversation!.apiKeyId).toBe('key-a')
    await refreshed.controller.delete(id)
    expect(refreshed.store.conversations).toEqual([])
  })
  test('current and historical images block incompatible routes without losing saved input', async () => {
    const image = {
      id: 'jpeg',
      name: 'photo.jpg',
      mediaType: 'image/jpeg' as const,
      dataUrl: 'data:image/jpeg;base64,aGVsbG8=',
    }
    const h = harness({ models: [model('route-a', { supports_image_input: true }), model('route-b')] })
    await h.controller.start()
    h.controller.selectModel('route-b')
    expect(await h.controller.send('Explain', [image])).toBe(false)
    expect(h.requests).toEqual([])
    expect(h.controller.snapshot.inputError?.code).toBe('CONSOLE_IMAGE_INPUT_UNSUPPORTED')
    h.controller.selectModel('route-a')
    expect(await h.controller.send('   ', [image])).toBe(false)
    await h.controller.send('Explain', [image])
    h.controller.selectModel('route-b')
    await h.controller.send('Continue')
    await h.controller.regenerate()
    expect(h.requests).toHaveLength(1)
    expect(h.controller.snapshot.currentConversation!.messages[0]).toMatchObject({ images: [image] })
  })
  test('attachment rejection and retry preserve original image bytes and the failed request effort', async () => {
    const image = {
      id: 'jpeg',
      name: 'photo.jpg',
      mediaType: 'image/jpeg' as const,
      dataUrl: 'data:image/jpeg;base64,aGVsbG8=',
    }
    const h = harness({
      models: [model('route-a', { supports_image_input: true })],
      script: function* (_, index) {
        if (index === 0)
          yield {
            type: 'response.failed',
            response: { error: { code: 'attachment_error', message: 'Attachment storage unavailable' } },
          }
        else yield complete('Accepted')
      },
    })
    await h.controller.start()
    h.controller.selectThinking('high')
    expect(await h.controller.send('Read the photo', [image])).toBe(false)
    expect(h.controller.snapshot.currentConversation!.messages[0]).toMatchObject({ images: [image] })
    h.controller.selectThinking('low')
    await h.controller.retry()
    expect(h.requests[1].request).toEqual(h.requests[0].request)
    expect(h.controller.snapshot.currentConversation!.messages.map((message) => message.role)).toEqual([
      'user',
      'assistant',
    ])
    expect(h.requests.every((request) => request.apiKey === 'ephemeral-secret')).toBe(true)
  })
  test('unsupported and temporary attachment references cannot become saved user images', async () => {
    const h = harness({ models: [model('route-a', { supports_image_input: true })] })
    await h.controller.start()
    expect(
      await h.controller.send('Read', [
        { id: 'bad', name: 'bad.png', mediaType: 'image/png', dataUrl: 'blob:temporary' },
      ]),
    ).toBe(false)
    expect(h.controller.snapshot.inputError?.code).toBe('CONSOLE_IMAGE_ATTACHMENT_INVALID')
    expect(h.controller.snapshot.conversations).toEqual([])
    expect(h.requests).toEqual([])
  })
  test.each([
    [null, 'default', { summary: 'auto' }],
    ['high', 'default', { summary: 'auto', effort: 'high' }],
    ['off', 'default', { summary: 'auto', effort: 'none' }],
    ['high', 'off', { summary: 'auto', effort: 'none' }],
    [null, 'low', { summary: 'auto', effort: 'low' }],
  ] as const)(
    'resolves selected reasoning without changing default label %#',
    async (defaultLevel, selection, reasoning) => {
      const h = harness({ models: [model('route-a', { default_thinking_level: defaultLevel })] })
      await h.controller.start()
      h.controller.selectThinking(selection)
      await h.controller.send('hello')
      expect(h.requests[0].request).toEqual({
        model: 'model-a',
        max_output_tokens: 64_000,
        stream: true,
        input: [{ role: 'user', content: 'hello' }],
        reasoning,
      })
      expect(h.controller.snapshot.currentConversation?.messages[1]).toMatchObject({ thinkingLevel: selection })
      expect(JSON.stringify(h.store.conversations)).not.toContain('ephemeral-secret')
    },
  )
  test.each(['completed', 'incomplete'] as const)('终态 %s 隐藏空思考但原样持久化并回放签名项', async (status) => {
    const raw = [
      { type: 'reasoning', id: 'signature-only', encrypted_content: 'opaque-empty', summary: [] },
      { type: 'reasoning', id: 'whitespace', encrypted_content: 'opaque-space', summary: [{ text: ' \n\t ' }] },
      { type: 'reasoning', id: 'readable', summary: [{ text: '  思考原文\n' }] },
      { type: 'reasoning', id: 'hidden', summary: [{ text: ' <!--private-->\t' }] },
      { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: '回答' }] },
    ]
    const snapshots: ConsoleChatSnapshot[] = []
    const h = harness({
      onSnapshot: (snapshot) => snapshots.push(snapshot),
      script: function* () {
        yield {
          type: status === 'incomplete' ? 'response.incomplete' : 'response.completed',
          response: { status, output: raw },
        }
      },
    })
    await h.controller.start()
    await h.controller.send('first')
    const answer = h.store.conversations[0].messages[1]
    if (answer.role !== 'assistant') throw new Error('Expected assistant')
    expect(answer.outputItems).toEqual(raw)
    expect(consoleReasoningActivities(answer).map(({ id, text }) => ({ id, text }))).toEqual([
      { id: 'readable', text: '  思考原文\n' },
    ])
    expect(consoleAssistantContent(answer)).toEqual({ text: '回答', thinking: '  思考原文\n' })
    expect(
      snapshots
        .flatMap((snapshot) => Object.values(snapshot.generations))
        .at(-1)
        ?.activities.map(({ id }) => id),
    ).toEqual(['readable'])
    const refreshed = harness({ store: h.store })
    await refreshed.controller.start()
    refreshed.controller.openConversation(h.store.conversations[0].id)
    await refreshed.controller.send('second')
    expect(refreshed.requests[0].request.input).toEqual([
      { role: 'user', content: 'first' },
      ...raw,
      { role: 'user', content: 'second' },
    ])
  })
  test.each(['stopped', 'failed'] as const)('历史 %s 仅过滤展示活动并保留原始部分文本', (status) => {
    const message = {
      id: 'history',
      role: 'assistant' as const,
      status,
      routeId: 'model-a',
      thinkingLevel: 'default' as const,
      outputItems: [{ type: 'reasoning', encrypted_content: 'opaque', summary: [] }],
      createdAt: '2026-01-01T00:00:00Z',
      partialThinking: ' \n\t',
      partialActivities: [
        { kind: 'thinking' as const, id: 'empty', at: 0, text: ' <!--private-->\n\t', live: false },
        { kind: 'thinking' as const, id: 'readable', at: 1, text: '  原文\n', live: false },
        { kind: 'thinking' as const, id: 'trailing', at: 2, text: '\t', live: false },
      ],
    }
    const original = structuredClone(message)
    expect(consoleReasoningActivities(message).map(({ id, text }) => ({ id, text }))).toEqual([
      { id: 'readable', text: '  原文\n' },
    ])
    expect(consoleAssistantContent(message).thinking).toBe('  原文\n')
    expect(consoleReasoningActivities({ ...message, partialActivities: undefined })).toEqual([])
    expect(message).toEqual(original)
  })
  test('completed output is authoritative, raw reasoning and markers replay without interpretation', async () => {
    const raw = [
      {
        type: 'reasoning',
        id: 'r',
        encrypted_content: 'opaque',
        summary: [{ type: 'summary_text', text: 'Summary<!--hidden-->' }],
        content: [{ text: 'Raw' }],
      },
      { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'Final<!--machine-marker-->' }] },
      { type: 'custom_projection', payload: 'untouched' },
    ]
    const h = harness({
      script: function* () {
        yield { type: 'response.output_text.delta', delta: 'Incorrect draft' }
        yield complete('', { output: raw, usage: { input_tokens: 12 } })
      },
    })
    await h.controller.start()
    await h.controller.send('first')
    const answer = h.controller.snapshot.currentConversation!.messages[1]
    if (answer.role !== 'assistant') throw new Error('Expected assistant')
    expect(consoleAssistantContent(answer)).toEqual({ text: 'Final', thinking: 'Summary' })
    await h.controller.send('second')
    expect(h.requests[1].request.input).toEqual([
      { role: 'user', content: 'first' },
      ...raw,
      { role: 'user', content: 'second' },
    ])
  })
  test.each([
    [
      { input_tokens: 12, input_tokens_details: { cached_tokens: 5 } },
      { inputTokens: 7, outputTokens: 3, cacheReadTokens: 5 },
    ],
    [
      { input_tokens: 12, input_tokens_details: { cached_tokens: 0 } },
      { inputTokens: 12, outputTokens: 3, cacheReadTokens: 0 },
    ],
    [
      { input_tokens: 3, input_tokens_details: { cached_tokens: 9 } },
      { inputTokens: 0, outputTokens: 3, cacheReadTokens: 9 },
    ],
    [
      { input_tokens: 12, input_tokens_details: { cached_tokens: 5, cache_write_tokens: 4 } },
      { inputTokens: 7, outputTokens: 3, cacheReadTokens: 5, cacheWriteTokens: 4 },
    ],
    [{ input_tokens: 12 }, { outputTokens: 3 }],
    [{ input_tokens_details: { cached_tokens: 5 } }, { outputTokens: 3, cacheReadTokens: 5 }],
    [{ input_tokens: 12, input_tokens_details: { cached_tokens: null } }, { outputTokens: 3 }],
  ])('persists net input and reported cache usage without inventing unknown operands %#', async (usage, expected) => {
    const h = harness({
      script: function* () {
        yield complete('Metered answer', { usage: { ...usage, output_tokens: 3 } })
      },
    })
    await h.controller.start()
    await h.controller.send('hello')
    expect(
      h.controller.snapshot.currentConversation!.messages.find((message) => message.role === 'assistant')?.usage,
    ).toEqual(expected)
    const refreshed = harness({ store: h.store })
    await refreshed.controller.start()
    refreshed.controller.openConversation(h.controller.snapshot.currentConversationId)
    expect(
      refreshed.controller.snapshot.currentConversation!.messages.find((message) => message.role === 'assistant')
        ?.usage,
    ).toEqual(expected)
  })
  test('reasoning falls back to readable raw content and missing usage remains absent', async () => {
    const h = harness({
      script: function* () {
        yield complete('Raw result', {
          output: [{ type: 'reasoning', content: [{ type: 'reasoning_text', text: 'Readable<!--private-->' }] }],
        })
      },
    })
    await h.controller.start()
    await h.controller.send('hello')
    const answer = h.controller.snapshot.currentConversation!.messages[1]
    if (answer.role !== 'assistant') throw new Error('Expected assistant')
    expect(consoleAssistantContent(answer)).toEqual({ text: '', thinking: 'Readable' })
    expect(answer.usage).toBeUndefined()
    expect(consoleVisibleText('Visible<!--streaming hidden')).toBe('Visible')
    expect(consoleVisibleText('Core-projection-delimiter')).toBe('Core-projection-delimiter')
  })
  test('incomplete output remains replayable', async () => {
    const h = harness({
      script: function* () {
        yield complete('truncated', { status: 'incomplete' })
      },
    })
    await h.controller.start()
    await h.controller.send('first')
    expect(h.controller.snapshot.currentConversation!.messages[1]).toMatchObject({ status: 'incomplete' })
    await h.controller.send('next')
    expect(h.requests[1].request.input).toContainEqual({
      type: 'message',
      role: 'assistant',
      content: [{ type: 'output_text', text: 'truncated' }],
    })
  })
  test('answer metadata retains the requested client route rather than an upstream model selector', async () => {
    const h = harness({
      script: function* () {
        yield complete('answer', { model: 'upstream-provider-model' })
      },
    })
    await h.controller.start()
    await h.controller.send('hello')
    expect(h.requests[0].request.model).toBe('model-a')
    expect(h.controller.snapshot.currentConversation!.messages[1]).toMatchObject({ routeId: 'model-a' })
    expect(h.controller.snapshot.selectedModelId).toBe('route-a')
  })
})

describe('stream lifecycle and races', () => {
  test.each(['completed', 'incomplete', 'stopped', 'failed'] as const)(
    'elapsed time freezes at %s and survives late events, refresh and later requests',
    async (status) => {
      const entered = deferred<void>()
      const resume = deferred<void>()
      const h = harness({
        script: async function* (_, index) {
          if (index > 0) {
            h.advance()
            yield complete('Next answer')
            return
          }
          h.advance()
          yield { type: 'response.output_text.delta', delta: 'Partial' }
          entered.resolve()
          await resume.promise
          if (status === 'failed') throw new Error('Upstream failed')
          yield { ...complete(), type: `response.${status === 'stopped' ? 'completed' : status}` }
        },
      })
      await h.controller.start()
      const pending = h.controller.send('First question')
      await entered.promise
      const id = h.controller.snapshot.currentConversationId!
      expect(h.store.conversations[0].messages[1]).toMatchObject({ elapsedMs: 1000, status: 'stopped' })
      h.advance()
      h.advance()
      if (status === 'stopped') await h.controller.stop()
      resume.resolve()
      await pending
      expect(h.controller.snapshot.currentConversation!.messages[1]).toMatchObject({ elapsedMs: 3000, status })
      h.advance()
      await h.controller.send('Next question')
      expect(h.controller.snapshot.currentConversation!.messages[1]).toMatchObject({ elapsedMs: 3000, status })
      expect(h.controller.snapshot.currentConversation!.messages[3]).toMatchObject({
        elapsedMs: 1000,
        status: 'completed',
      })
      const refreshed = harness({ store: h.store })
      await refreshed.controller.start()
      refreshed.controller.openConversation(id)
      expect(refreshed.controller.snapshot.currentConversation!.messages[1]).toMatchObject({ elapsedMs: 3000, status })
    },
  )
  test('流式思考在非空 delta 后才显示并保持公开 id 与逐项生命周期', async () => {
    const h = harness({
      script: function* () {
        const activities = () => Object.values(h.controller.snapshot.generations)[0].activities
        yield { type: 'response.output_item.added', output_index: 0, item: { type: 'reasoning', id: 'first' } }
        expect(activities()).toEqual([])
        yield { type: 'response.reasoning_summary_text.delta', output_index: 0, delta: ' \n\t' }
        expect(activities()).toEqual([])
        expect(Object.values(h.controller.snapshot.generations)[0].summary).toBe(' \n\t')
        yield { type: 'response.reasoning_summary_text.delta', output_index: 0, delta: '思考' }
        expect(activities()).toMatchObject([{ id: 'first', text: ' \n\t思考', live: true }])
        yield {
          type: 'response.output_item.done',
          output_index: 0,
          item: { type: 'reasoning', id: 'first', summary: [{ text: ' \n\t思考' }] },
        }
        yield {
          type: 'response.output_item.added',
          output_index: 2,
          item: { type: 'reasoning', id: 'latest', encrypted_content: 'opaque', summary: [{ text: '\t ' }] },
        }
        expect(activities()).toMatchObject([{ id: 'first', live: false }])
        yield { type: 'response.reasoning_summary_text.delta', output_index: 2, item_id: 'latest', delta: '最新思考' }
        expect(activities()).toMatchObject([
          { id: 'first', live: false },
          { id: 'latest', text: '\t 最新思考', live: true },
        ])
        yield complete()
      },
    })
    await h.controller.start()
    expect(await h.controller.send('Explain')).toBe(true)
  })
  test('thinking is followed only once a later text or tool block starts, not by its own completion', async () => {
    const h = harness({
      script: function* () {
        const followed = () => Object.values(h.controller.snapshot.generations)[0].followedThinkingIds
        yield { type: 'response.reasoning_summary_text.delta', output_index: 0, item_id: 'plan', delta: 'Plan' }
        yield {
          type: 'response.output_item.done',
          output_index: 0,
          item: { type: 'reasoning', id: 'plan', summary: [{ text: 'Plan' }] },
        }
        expect(followed()).toEqual([])
        yield { type: 'response.output_item.added', output_index: 1, item: { type: 'function_call', id: 'call' } }
        expect(followed()).toEqual(['plan'])
        yield { type: 'response.reasoning_summary_text.delta', output_index: 2, item_id: 'check', delta: 'Check' }
        expect(followed()).toEqual(['plan'])
        yield { type: 'response.output_text.delta', output_index: 3, delta: 'Answer' }
        expect(followed()).toEqual(['plan', 'check'])
        yield complete()
      },
    })
    await h.controller.start()
    expect(await h.controller.send('Explain')).toBe(true)
  })
  test('editing a user message keeps its images, drops later turns and replays the edited text', async () => {
    const image = {
      id: 'png',
      name: 'a.png',
      mediaType: 'image/png' as const,
      dataUrl: 'data:image/png;base64,aGVsbG8=',
    }
    const h = harness({ models: [model('route-a', { supports_image_input: true })] })
    await h.controller.start()
    await h.controller.send('First question', [image])
    await h.controller.send('Second question')
    const [first] = h.controller.snapshot.currentConversation!.messages
    expect(await h.controller.edit(first.id, 'Edited question')).toBe(true)
    const messages = h.controller.snapshot.currentConversation!.messages
    expect(messages).toHaveLength(2)
    expect(messages[0]).toMatchObject({ role: 'user', text: 'Edited question', images: [image] })
    expect(messages[0].id).not.toBe(first.id)
    expect(h.requests[2].request.input).toEqual([
      {
        role: 'user',
        content: [
          { type: 'input_text', text: 'Edited question' },
          { type: 'input_image', image_url: image.dataUrl },
        ],
      },
    ])
    const saved = structuredClone(messages)
    h.store.failure = new Error('Storage quota exhausted')
    expect(await h.controller.edit(messages[0].id, 'Unsaved edit')).toBe(false)
    expect(h.controller.snapshot.currentConversation!.messages).toEqual(saved)
    expect(h.requests).toHaveLength(3)
  })
  test('reasoning items retain public identity, output order, per-item completion and authoritative fallback', async () => {
    const snapshots: ConsoleChatSnapshot[] = []
    const h = harness({
      onSnapshot: (snapshot) => snapshots.push(snapshot),
      script: function* () {
        yield {
          type: 'response.output_item.added',
          output_index: 0,
          item: { type: 'reasoning', id: 'first', status: 'in_progress' },
        }
        yield {
          type: 'response.reasoning_text.delta',
          output_index: 0,
          item_id: 'first',
          content_index: 0,
          delta: 'Readable original',
        }
        yield {
          type: 'response.reasoning_summary_text.delta',
          output_index: 0,
          item_id: 'first',
          summary_index: 0,
          delta: 'Draft summary',
        }
        yield {
          type: 'response.reasoning_summary_text.done',
          output_index: 0,
          item_id: 'first',
          summary_index: 0,
          text: 'Final summary',
        }
        yield {
          type: 'response.output_item.done',
          output_index: 0,
          item: { type: 'reasoning', id: 'first', summary: [{ type: 'summary_text', text: 'Final summary' }] },
        }
        yield {
          type: 'response.output_item.added',
          output_index: 2,
          item: { type: 'reasoning', id: 'second', status: 'in_progress' },
        }
        yield {
          type: 'response.reasoning_text.delta',
          output_index: 2,
          item_id: 'second',
          content_index: 0,
          delta: 'Second original<!--opaque-->',
        }
        yield complete('', {
          output: [
            { type: 'reasoning', id: 'first', summary: [{ type: 'summary_text', text: 'Authoritative summary' }] },
            {
              type: 'reasoning',
              id: 'second',
              content: [{ type: 'reasoning_text', text: 'Authoritative original' }],
              encrypted_content: 'never display',
            },
          ],
        })
      },
    })
    await h.controller.start()
    await h.controller.send('Reason')
    const generations = snapshots.flatMap((snapshot) => Object.values(snapshot.generations))
    expect(
      generations.some((generation) =>
        generation.activities.some(
          (activity) => activity.id === 'first' && activity.live && activity.text === 'Draft summary',
        ),
      ),
    ).toBe(true)
    expect(
      generations.some(
        (generation) =>
          generation.activities.length === 2 &&
          generation.activities[0].id === 'first' &&
          !generation.activities[0].live &&
          generation.activities[1].id === 'second' &&
          generation.activities[1].live,
      ),
    ).toBe(true)
    const answer = h.controller.snapshot.currentConversation!.messages[1]
    if (answer.role !== 'assistant') throw new Error('Expected assistant')
    expect(consoleReasoningActivities(answer).map(({ id, text, live }) => ({ id, text, live }))).toEqual([
      { id: 'first', text: 'Authoritative summary', live: false },
      { id: 'second', text: 'Authoritative original', live: false },
    ])
  })
  test.each(['stop', 'fail'] as const)(
    'interrupted reasoning preserves all readable items and partial answer after %s and refresh',
    async (ending) => {
      const entered = deferred<void>()
      const resume = deferred<void>()
      const h = harness({
        script: async function* () {
          yield { type: 'response.output_item.added', output_index: 0, item: { type: 'reasoning', id: 'r1' } }
          yield { type: 'response.reasoning_summary_text.delta', output_index: 0, item_id: 'r1', delta: 'First' }
          yield {
            type: 'response.output_item.done',
            output_index: 0,
            item: { type: 'reasoning', id: 'r1', summary: [{ text: 'First' }] },
          }
          yield { type: 'response.output_item.added', output_index: 1, item: { type: 'reasoning', id: 'r2' } }
          yield { type: 'response.reasoning_text.delta', output_index: 1, item_id: 'r2', delta: 'Second<!--private-->' }
          yield {
            type: 'response.output_item.added',
            output_index: 2,
            item: {
              type: 'reasoning',
              id: 'empty-signature',
              encrypted_content: 'opaque',
              summary: [{ text: ' \n\t' }],
            },
          }
          yield { type: 'response.output_text.delta', delta: 'Partial answer' }
          entered.resolve()
          await resume.promise
          yield {
            type: 'response.failed',
            response: { error: { message: 'Upstream rejected attachment', code: 'attachment_error' } },
          }
        },
      })
      await h.controller.start()
      const pending = h.controller.send('Explain')
      await entered.promise
      const id = h.controller.snapshot.currentConversationId!
      if (ending === 'stop') await h.controller.stop()
      resume.resolve()
      expect(await pending).toBe(false)
      const refreshed = harness({ store: h.store })
      await refreshed.controller.start()
      refreshed.controller.openConversation(id)
      const answer = refreshed.controller.snapshot.currentConversation!.messages[1]
      if (answer.role !== 'assistant') throw new Error('Expected assistant')
      expect(answer.status).toBe(ending === 'stop' ? 'stopped' : 'failed')
      expect(consoleAssistantContent(answer)).toEqual({ text: 'Partial answer', thinking: 'First\n\nSecond' })
      expect(consoleReasoningActivities(answer).map(({ id, live }) => ({ id, live }))).toEqual([
        { id: 'r1', live: false },
        { id: 'r2', live: false },
      ])
    },
  )
  test('published conversation snapshots remain stable when later messages and titles change', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.send('First question')
    const published = h.controller.snapshot
    await h.controller.send('Second question')
    await h.controller.rename(published.currentConversationId!, 'Renamed')
    expect(published.currentConversation?.title).toBe('First question')
    expect(published.currentConversation?.messages.map((message) => message.role)).toEqual(['user', 'assistant'])
    expect(h.controller.snapshot.currentConversation?.title).toBe('Renamed')
  })
  test('live checkpoints recover on refresh, stopping replays only visible text and ignores late completion', async () => {
    const delivered = deferred<void>()
    const resume = deferred<void>()
    const h = harness({
      script: async function* () {
        yield { type: 'response.reasoning_text.delta', delta: 'Raw reasoning' }
        yield { type: 'response.reasoning_summary_text.delta', delta: 'Summary' }
        yield { type: 'response.output_text.delta', delta: 'Partial<!--private-->' }
        delivered.resolve()
        await resume.promise
        yield complete('Late result')
      },
    })
    await h.controller.start()
    const pending = h.controller.send('first')
    const id = h.controller.snapshot.currentConversationId!
    expect(id).toBeTruthy()
    await delivered.promise
    expect(h.controller.snapshot.generations[id]).toMatchObject({
      text: 'Partial<!--private-->',
      summary: 'Summary',
      reasoning: 'Raw reasoning',
    })
    const refreshed = harness({ store: h.store })
    await refreshed.controller.start()
    refreshed.controller.openConversation(id)
    expect(refreshed.controller.snapshot.currentConversation!.messages[1]).toMatchObject({
      status: 'stopped',
      partialText: 'Partial',
      partialThinking: 'Summary',
    })
    await h.controller.send('forbidden concurrent')
    expect(h.requests.length).toBe(1)
    await h.controller.stop()
    expect(h.requests[0].signal.aborted).toBe(true)
    resume.resolve()
    await pending
    expect(h.controller.snapshot.currentConversation!.messages[1]).toMatchObject({
      status: 'stopped',
      partialText: 'Partial',
    })
    await refreshed.controller.send('next')
    expect(refreshed.requests[0].request.input).toEqual([
      { role: 'user', content: 'first' },
      { role: 'assistant', content: 'Partial' },
      { role: 'user', content: 'next' },
    ])
  })
  test('user input, not interleaved output or completion, orders recent and persisted conversations', async () => {
    const entered = [deferred<void>(), deferred<void>()]
    const release = [deferred<void>(), deferred<void>()]
    const h = harness({
      script: async function* (_, index) {
        entered[index].resolve()
        await release[index].promise
        yield { type: 'response.output_text.delta', delta: `chunk ${index}` }
        yield complete(`answer ${index}`)
      },
    })
    await h.controller.start()
    const first = h.controller.send('first')
    await entered[0].promise
    h.advance()
    h.controller.newConversation()
    const second = h.controller.send('second')
    await entered[1].promise
    h.advance()
    release[0].resolve()
    await first
    expect(h.controller.snapshot.conversations.map((item) => item.title)).toEqual(['second', 'first'])
    expect(h.controller.findConversations('').map((item) => item.title)).toEqual(['second', 'first'])
    release[1].resolve()
    await second
    const [older, newer] = h.store.conversations
    expect(older.updatedAt).toBe(older.messages[0].createdAt)
    h.store.conversations.push({ ...older, id: 'empty', messages: [], createdAt: '2026-01-01T00:00:00.500Z' })
    older.updatedAt = '2027-01-01T00:00:00.000Z'
    const restored = harness({ store: h.store })
    await restored.controller.start()
    expect(restored.controller.snapshot.conversations.map((item) => item.id)).toEqual([newer.id, 'empty', older.id])
    restored.controller.openConversation(older.id)
    restored.advance()
    restored.advance()
    await restored.controller.regenerate()
    expect(restored.controller.snapshot.conversations[0].id).toBe(newer.id)
    await restored.controller.edit(older.messages[0].id, 'revised')
    expect(restored.controller.snapshot.conversations[0].id).toBe(older.id)
  })
  test('invalid input dates sort at epoch zero, with stable IDs for ties', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.send('valid')
    const valid = h.store.conversations[0]
    h.store.conversations.push(
      { ...valid, id: 'zz-broken', messages: [{ ...valid.messages[0], createdAt: 'invalid' }] },
      { ...valid, id: 'epoch', messages: [], createdAt: '1970-01-01T00:00:00Z' },
      { ...valid, id: 'before', messages: [], createdAt: '1969-01-01T00:00:00Z' },
    )
    const restored = harness({ store: h.store })
    await restored.controller.start()
    expect(restored.controller.snapshot.conversations.map((item) => item.id)).toEqual([
      valid.id,
      'zz-broken',
      'epoch',
      'before',
    ])
  })

  test('different conversations generate concurrently and retain independent model and effort selections', async () => {
    const resume = deferred<void>()
    const entered = [deferred<void>(), deferred<void>()]
    const h = harness({
      models: [model(), model('route-b')],
      script: async function* (_, index) {
        entered[index].resolve()
        await resume.promise
        yield complete(`answer ${index}`)
      },
    })
    await h.controller.start()
    h.controller.selectModel('route-a')
    h.controller.selectThinking('high')
    const first = h.controller.send('first')
    const firstId = h.controller.snapshot.currentConversationId!
    await entered[0].promise
    h.controller.newConversation()
    h.controller.selectModel('route-b')
    h.controller.selectThinking('low')
    const second = h.controller.send('second')
    await entered[1].promise
    expect(Object.keys(h.controller.snapshot.generations)).toHaveLength(2)
    h.controller.openConversation(firstId)
    expect(h.controller.snapshot.selectedModelId).toBe('route-a')
    expect(h.controller.snapshot.thinkingSelection).toBe('high')
    resume.resolve()
    await Promise.all([first, second])
    expect(h.controller.snapshot.generations).toEqual({})
  })
  test.each(['delete', 'clear'] as const)('deleting live data prevents resurrection after %s', async (operation) => {
    const entered = deferred<void>()
    const late = deferred<void>()
    const h = harness({
      script: async function* () {
        entered.resolve()
        await late.promise
        yield complete('must not resurrect')
      },
    })
    await h.controller.start()
    const pending = h.controller.send('hello')
    const id = h.controller.snapshot.currentConversationId!
    await entered.promise
    if (operation === 'delete') await h.controller.delete(id)
    else await h.controller.clearAll()
    expect(h.requests[0].signal.aborted).toBe(true)
    late.resolve()
    await pending
    expect(h.controller.snapshot.conversations).toEqual([])
    expect(h.store.conversations).toEqual([])
  })
  test('serialized checkpoints cannot overwrite terminal output or deletion', async () => {
    const gate = deferred<void>()
    const h = harness()
    await h.controller.start()
    h.store.gate = gate.promise
    const pending = h.controller.send('hello')
    const id = h.controller.snapshot.currentConversationId!
    const deleting = h.controller.delete(id)
    gate.resolve()
    await Promise.all([pending, deleting])
    expect(h.store.conversations).toEqual([])
    expect(h.requests).toEqual([])
  })
  test('streaming saves finish before the authoritative terminal save', async () => {
    const h = harness({
      script: function* () {
        yield { type: 'response.output_text.delta', delta: 'streamed draft' }
        yield complete('authoritative result')
      },
    })
    await h.controller.start()
    await h.controller.send('hello')
    const reloaded = harness({ store: h.store })
    await reloaded.controller.start()
    reloaded.controller.openConversation(h.controller.snapshot.currentConversationId)
    const answer = reloaded.controller.snapshot.currentConversation!.messages[1]
    if (answer.role !== 'assistant') throw new Error('Expected assistant')
    expect(consoleAssistantContent(answer).text).toBe('authoritative result')
  })
  test('an initial store failure preserves the draft boundary and never starts upstream or claims saved history', async () => {
    const h = harness()
    await h.controller.start()
    const failure = new Error('disk full')
    h.store.failure = failure
    expect(await h.controller.send('hello')).toBe(false)
    expect(h.controller.snapshot.storageError).toBe(failure)
    expect(h.requests).toEqual([])
    expect(h.controller.snapshot.currentConversation).toBeNull()
    expect(h.store.conversations).toEqual([])
    h.store.failure = null
    expect(await h.controller.send('hello')).toBe(true)
    expect(h.controller.snapshot.storageError).toBeNull()
  })
  test('unsaved replacement generation cannot discard the previous authoritative answer', async () => {
    const h = harness({ models: [model('route-a', { supports_image_input: true })] })
    await h.controller.start()
    await h.controller.send('Saved question', [
      { id: 'original', name: 'original.png', mediaType: 'image/png', dataUrl: 'data:image/png;base64,aGVsbG8=' },
    ])
    const saved = structuredClone(h.controller.snapshot.currentConversation!.messages)
    h.store.failure = new Error('Storage quota exhausted')
    await h.controller.regenerate()
    expect(h.requests).toHaveLength(1)
    expect(h.controller.snapshot.currentConversation!.messages).toEqual(saved)
    expect(h.store.conversations[0].messages).toEqual(saved)
    expect(await h.controller.send('Unsaved next question')).toBe(false)
    expect(h.controller.snapshot.currentConversation!.messages).toEqual(saved)
    expect(h.requests).toHaveLength(1)
  })
  test('stopAll interrupts every conversation without depending on iterator cooperation', async () => {
    const resume = deferred<void>()
    const entered = [deferred<void>(), deferred<void>()]
    const h = harness({
      script: async function* (_, index) {
        yield { type: 'response.output_text.delta', delta: `partial ${index}` }
        entered[index].resolve()
        await resume.promise
        yield complete('late')
      },
    })
    await h.controller.start()
    const first = h.controller.send('first')
    await entered[0].promise
    h.controller.newConversation()
    const second = h.controller.send('second')
    await entered[1].promise
    await h.controller.stopAll()
    expect(h.requests.every((request) => request.signal.aborted)).toBe(true)
    expect(h.controller.snapshot.generations).toEqual({})
    expect(h.store.conversations.map((conversation) => conversation.messages[1])).toMatchObject([
      { status: 'stopped', partialText: 'partial 0' },
      { status: 'stopped', partialText: 'partial 1' },
    ])
    resume.resolve()
    await Promise.all([first, second])
  })
  test('load and catalog failures remain explicit and do not create conversations', async () => {
    class UnreadableStore extends MemoryStore {
      override load(): Promise<Awaited<ReturnType<ConversationStore['load']>>> {
        return Promise.reject(new Error('History is unavailable'))
      }
    }
    const h = harness({ store: new UnreadableStore() })
    await h.controller.start()
    expect(h.controller.snapshot.loadError).toBeInstanceOf(Error)
    expect(h.controller.snapshot.storageError).toBeInstanceOf(Error)
    await h.controller.send('blocked')
    expect(h.requests).toEqual([])
    const catalog = harness()
    catalog.failCatalog(new Error('Catalog unavailable'))
    await catalog.controller.start()
    expect(catalog.controller.snapshot.catalogError).toBeInstanceOf(Error)
    expect(catalog.controller.snapshot.loading).toBe(false)
    expect(catalog.controller.snapshot.blocker).toBeNull()
  })
  test('manual history retry recovers a temporary local storage failure', async () => {
    class RecoverableStore extends MemoryStore {
      available = false
      override load() {
        if (!this.available) return Promise.reject(new Error('History is temporarily unavailable'))
        return super.load('default')
      }
    }
    const store = new RecoverableStore()
    const h = harness({ store })
    await h.controller.start()
    store.available = true
    await h.controller.start()
    await h.controller.send('After storage recovery')
    expect(h.controller.snapshot.loadError).toBeNull()
    expect(h.requests[0]?.request.input).toEqual([{ role: 'user', content: 'After storage recovery' }])
  })
})

describe('failures, authorization and local history', () => {
  test('refusal text is visible, searchable and preserved for raw replay', async () => {
    const output = [
      {
        type: 'message',
        role: 'assistant',
        content: [{ type: 'refusal', refusal: 'Cannot assist with that request.' }],
      },
    ]
    const h = harness({
      script: function* () {
        yield complete('', { output })
      },
    })
    await h.controller.start()
    await h.controller.send('question')
    const answer = h.controller.snapshot.currentConversation!.messages[1]
    if (answer.role !== 'assistant') throw new Error('Expected assistant answer')
    expect(consoleAssistantContent(answer).text).toBe('Cannot assist with that request.')
    expect(h.controller.findConversations('cannot assist')).toHaveLength(1)
    await h.controller.send('next')
    expect(h.requests[1].request.input).toContainEqual(output[0])
  })
  test('stopping a refusal delta keeps its visible text for the next turn', async () => {
    const ready = deferred<void>()
    const h = harness({
      script: async function* (signal, index) {
        if (index) {
          yield complete()
          return
        }
        yield { type: 'response.refusal.delta', delta: 'Cannot assist.' }
        ready.resolve()
        await new Promise<void>((resolve) => signal.addEventListener('abort', () => resolve(), { once: true }))
      },
    })
    await h.controller.start()
    const sending = h.controller.send('question')
    await ready.promise
    await h.controller.stop()
    await sending
    await h.controller.send('next')
    expect(h.requests[1].request.input).toContainEqual({ role: 'assistant', content: 'Cannot assist.' })
  })
  test('an expired Key publishes the read-only state when Send is rejected', async () => {
    const published: ConsoleChatSnapshot[] = []
    const h = harness({
      keys: [key('key-a', { expires_at: '2026-01-01T00:00:02Z' })],
      onSnapshot: (snapshot) => published.push(snapshot),
    })
    await h.controller.start()
    await h.controller.send('before expiry')
    h.advance()
    h.advance()
    await h.controller.send('after expiry')
    expect(h.requests).toHaveLength(1)
    expect(published.at(-1)!.readOnlyReason).toBe('expired')
  })
  test('a removed failed model disables retry while regeneration uses its replacement', async () => {
    const h = harness({
      models: [model(), model('route-b')],
      script: function* (_, index) {
        if (!index) throw new Error('Original model unavailable')
        yield complete('replacement answer')
      },
    })
    await h.controller.start()
    h.controller.selectModel('route-a')
    await h.controller.send('question')
    h.state.models = [model('route-b')]
    await h.controller.refreshCatalog()
    expect(h.controller.snapshot.selectedModelId).toBe('route-b')
    expect(h.controller.snapshot.retryModelAvailable).toBe(false)
    await h.controller.regenerate()
    expect(h.requests[1].request.model).toBe('model-b')
  })
  test.each(['delete', 'clearAll'] as const)('failed %s preserves history and can be retried', async (command) => {
    class FailingDeletionStore extends MemoryStore {
      unavailable = true
      override deleteConversation(id: string) {
        return this.unavailable ? Promise.reject(new Error('Deletion unavailable')) : super.deleteConversation(id)
      }
      override clearConversations() {
        return this.unavailable ? Promise.reject(new Error('Deletion unavailable')) : super.clearConversations()
      }
    }
    const store = new FailingDeletionStore()
    const h = harness({ store })
    await h.controller.start()
    await h.controller.send('Keep me until deletion succeeds')
    const id = h.controller.snapshot.currentConversationId!
    const remove = () => (command === 'delete' ? h.controller.delete(id) : h.controller.clearAll())
    await rejects(remove, /Deletion unavailable/)
    expect(h.controller.snapshot.currentConversationId).toBe(id)
    expect(h.controller.snapshot.conversations[0].title).toBe('Keep me until deletion succeeds')
    expect((await store.load('default')).conversations[0].id).toBe(id)
    store.unavailable = false
    await remove()
    expect(h.controller.snapshot.conversations).toEqual([])
    expect((await store.load('default')).conversations).toEqual([])
  })
  test('a failed rename retains the saved title and reports failure', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.send('Original title')
    h.store.failure = new Error('Storage unavailable')
    await rejects(
      () => h.controller.rename(h.controller.snapshot.currentConversationId!, 'New title'),
      /Storage unavailable/,
    )
    expect(h.controller.snapshot.currentConversation!.title).toBe('Original title')
    expect((await h.store.load('default')).conversations[0].title).toBe('Original title')
  })
  test.each(['delete', 'clearAll'] as const)('edits cannot resurrect history while %s is pending', async (command) => {
    const entered = deferred<void>()
    const release = deferred<void>()
    class PendingDeletionStore extends MemoryStore {
      override async deleteConversation(id: string) {
        entered.resolve()
        await release.promise
        await super.deleteConversation(id)
      }
      override async clearConversations() {
        entered.resolve()
        await release.promise
        await super.clearConversations()
      }
    }
    const store = new PendingDeletionStore()
    const h = harness({ store, models: [model(), model('route-b')] })
    await h.controller.start()
    h.controller.selectModel('route-a')
    await h.controller.send('Original title')
    const id = h.controller.snapshot.currentConversationId!
    const deleting = command === 'delete' ? h.controller.delete(id) : h.controller.clearAll()
    await entered.promise
    h.controller.selectModel('route-b')
    h.controller.selectThinking('high')
    const renaming = h.controller.rename(id, 'Do not resurrect')
    release.resolve()
    await Promise.all([deleting, renaming])
    expect((await store.load('default')).conversations).toEqual([])
  })
  test.each([true, false])('stream checkpoints keep committed titles when rename fails=%s', async (fails) => {
    const renameEntered = deferred<void>()
    const renameRelease = deferred<void>()
    const streamReady = deferred<void>()
    const streamMore = deferred<void>()
    const checkpointPublished = deferred<void>()
    const checkpointSaved = deferred<void>()
    const finish = deferred<void>()
    class PendingRenameStore extends MemoryStore {
      override async saveConversation(conversation: ConsoleConversation) {
        const last = conversation.messages.at(-1)
        if (
          conversation.title === 'Proposed title' &&
          last?.role === 'assistant' &&
          last.status === 'stopped' &&
          !conversation.messages.some(
            (message) => message.role === 'assistant' && message.partialText?.includes('while rename'),
          )
        ) {
          renameEntered.resolve()
          await renameRelease.promise
          if (fails) throw new Error('Rename failed')
        }
        await super.saveConversation(conversation)
        if (
          conversation.messages.some(
            (message) => message.role === 'assistant' && message.partialText?.includes('while rename'),
          )
        )
          checkpointSaved.resolve()
      }
    }
    const store = new PendingRenameStore()
    const h = harness({
      store,
      onSnapshot: (snapshot) => {
        if (Object.values(snapshot.generations).some((generation) => generation.text.includes('while rename')))
          checkpointPublished.resolve()
      },
      script: async function* () {
        yield { type: 'response.output_text.delta', delta: 'First ' }
        streamReady.resolve()
        await streamMore.promise
        yield { type: 'response.output_text.delta', delta: 'while rename' }
        await finish.promise
        yield complete('Completed')
      },
    })
    await h.controller.start()
    const sending = h.controller.send('Original title')
    await streamReady.promise
    const renaming = h.controller.rename(h.controller.snapshot.currentConversationId!, 'Proposed title')
    await renameEntered.promise
    streamMore.resolve()
    await checkpointPublished.promise
    renameRelease.resolve()
    if (fails) await rejects(renaming, /Rename failed/)
    else await renaming
    await checkpointSaved.promise
    try {
      expect((await store.load('default')).conversations[0].title).toBe(fails ? 'Original title' : 'Proposed title')
    } finally {
      finish.resolve()
      await sending
    }
  })
  test('unavailable catalog does not label a stored Key as deleted', async () => {
    const original = harness()
    await original.controller.start()
    await original.controller.send('Persisted history')
    const h = harness({ store: original.store })
    h.failCatalog(new Error('Directory unavailable'))
    await h.controller.start()
    h.controller.openConversation(original.controller.snapshot.currentConversationId)
    expect(h.controller.snapshot.catalogError).toBeInstanceOf(Error)
    expect(h.controller.snapshot.readOnlyReason).toBeNull()
    expect(h.controller.readOnlyReasonFor(original.controller.snapshot.currentConversationId!)).toBeNull()
  })
  test('manual retry retains original history and resolved reasoning after selection changes and refresh', async () => {
    const h = harness({
      models: [model('route-a', { default_thinking_level: 'high' }), model('route-b')],
      script: function* (_, index) {
        if (index === 0) throw Object.assign(new Error('Try later'), { status: 429, code: 'rate_limit' })
        yield complete('retry result')
      },
    })
    await h.controller.start()
    h.controller.selectModel('route-a')
    await h.controller.send('question')
    expect(h.requests.length).toBe(1)
    expect(h.controller.snapshot.currentConversation!.messages[1]).toMatchObject({
      status: 'failed',
      error: { message: 'Try later' },
    })
    h.controller.selectModel('route-b')
    h.controller.selectThinking('low')
    await h.controller.rename(h.controller.snapshot.currentConversationId!, 'Saved question')
    h.state.models[0].default_thinking_level = 'off'
    await h.controller.refreshCatalog()
    const retry = harness({ store: h.store, models: h.state.models })
    await retry.controller.start()
    retry.controller.openConversation(h.controller.snapshot.currentConversationId)
    await retry.controller.retry()
    expect(retry.requests[0].request).toEqual(h.requests[0].request)
    expect(retry.controller.snapshot.currentConversation!.messages).toHaveLength(2)
    await retry.controller.regenerate()
    expect(retry.requests[1].request).toEqual({
      model: 'model-b',
      max_output_tokens: 64_000,
      stream: true,
      input: [{ role: 'user', content: 'question' }],
      reasoning: { summary: 'auto', effort: 'low' },
    })
    expect(retry.controller.snapshot.currentConversation!.messages).toHaveLength(2)
  })
  test('failed errors stay out of later replay and truncated streams fail without automatic retry', async () => {
    const h = harness({
      script: function* (_, index) {
        if (index === 0) {
          yield { type: 'response.output_text.delta', delta: 'discard' }
          return
        }
        yield complete()
      },
    })
    await h.controller.start()
    await h.controller.send('first')
    expect(h.requests.length).toBe(1)
    expect(h.controller.snapshot.currentConversation!.messages[1]).toMatchObject({ status: 'failed' })
    await h.controller.send('second')
    expect(h.requests[1].request.input).toEqual([
      { role: 'user', content: 'first' },
      { role: 'user', content: 'second' },
    ])
  })
  test.each(['deleted', 'disabled', 'expired'] as const)('locked Key becomes read-only when %s', async (reason) => {
    const h = harness({ keys: [key(), key('key-b')] })
    await h.controller.start()
    h.controller.selectKey('key-a')
    await h.controller.send('hello')
    h.controller.selectKey('key-b')
    expect(h.controller.snapshot.selectedKeyId).toBe('key-a')
    if (reason === 'deleted') h.state.apiKeys = []
    if (reason === 'disabled') h.state.apiKeys[0].is_enabled = false
    if (reason === 'expired') h.state.apiKeys[0].expires_at = '2026-01-01 00:00:00'
    await h.controller.refreshCatalog()
    expect(h.controller.snapshot.readOnlyReason).toBe(reason)
    await h.controller.send('blocked')
    await h.controller.retry()
    await h.controller.regenerate()
    expect(h.requests.length).toBe(1)
  })
  test('clock expiry and unavailable models do not confuse identity validity', async () => {
    const h = harness({ keys: [key('key-a', { expires_at: '2026-01-01 00:00:01' })] })
    await h.controller.start()
    await h.controller.send('hello')
    h.state.models = []
    await h.controller.refreshCatalog()
    expect(h.controller.snapshot.readOnlyReason).toBeNull()
    expect(h.controller.snapshot.selectedModelId).toBeNull()
    h.advance()
    expect(h.controller.snapshot.readOnlyReason).toBe('expired')
  })
  test('authentication failures refresh catalog but keep the gateway error if refresh fails', async () => {
    const h = harness({
      script: () => {
        h.state.apiKeys[0].is_enabled = false
        throw Object.assign(new Error('Original gateway failure'), { status: 401, code: 'invalid_api_key' })
      },
    })
    await h.controller.start()
    await h.controller.send('hello')
    expect(h.controller.snapshot.readOnlyReason).toBe('disabled')
    const failed = harness({
      script: () => {
        failed.failCatalog(new Error('Admin session expired'))
        throw Object.assign(new Error('Original failure'), { status: 401 })
      },
    })
    await failed.controller.start()
    await failed.controller.send('hello')
    expect(failed.controller.snapshot.catalogError).toBeInstanceOf(Error)
    expect(failed.controller.snapshot.currentConversation!.messages[1]).toMatchObject({
      error: { message: 'Original failure' },
    })
  })
  test.each(['STRAVIA_AUTH_ERROR', 'STRAVIA_FORBIDDEN', 'STRAVIA_NOT_FOUND'])(
    'gateway stream code %s refreshes identity and model state',
    async (code) => {
      const h = harness({
        models: [model(), model('route-b')],
        script: function* () {
          if (code === 'STRAVIA_AUTH_ERROR') h.state.apiKeys[0].is_enabled = false
          else h.state.models[0].is_enabled = false
          yield {
            type: 'response.failed',
            response: { status: 'failed', error: { code, message: 'Gateway rejected the request' } },
          }
        },
      })
      await h.controller.start()
      h.controller.selectModel('route-a')
      await h.controller.send('Refresh rejected selection')
      expect(h.controller.snapshot.currentConversation?.messages[1]).toMatchObject({
        status: 'failed',
        error: { code },
      })
      if (code === 'STRAVIA_AUTH_ERROR') expect(h.controller.snapshot.readOnlyReason).toBe('disabled')
      else {
        expect(h.controller.snapshot.readOnlyReason).toBeNull()
        expect(h.controller.snapshot.selectedModelId).toBe('route-b')
      }
    },
  )
  test('titles truncate graphemes, activity sorts, body searches, rename and missing addresses work', async () => {
    const h = harness()
    await h.controller.start()
    await h.controller.send(`${'👨‍👩‍👧‍👦'.repeat(41)}\nsecond line`)
    const first = h.controller.snapshot.currentConversationId!
    expect(h.controller.snapshot.currentConversation!.title).toBe('👨‍👩‍👧‍👦'.repeat(40))
    h.advance()
    h.controller.newConversation()
    await h.controller.send('Searchable body')
    const second = h.controller.snapshot.currentConversationId!
    expect(h.controller.snapshot.conversations.map((item) => item.id)).toEqual([second, first])
    await h.controller.rename(first, ' Renamed ')
    expect(h.controller.findConversations('renamed').map((item) => item.id)).toEqual([first])
    expect(h.controller.findConversations('SEARCHABLE').map((item) => item.id)).toEqual([second])
    h.controller.openConversation('missing')
    expect(h.controller.snapshot.missingConversation).toBe(true)
    await h.controller.send('must not create')
    expect(h.controller.snapshot.conversations).toHaveLength(2)
    await h.controller.delete(first)
    await h.controller.clearAll()
    expect(h.store.conversations).toEqual([])
  })
  test('new conversation asynchronously updates title from platform LLM only once and preserves fallback on failure', async () => {
    const calls: { apiKeyId: string; userMessage: string; assistantMessage?: string }[] = []
    const h = harness({
      generateTitle: (input) => {
        calls.push(input)
        return Promise.resolve('SQLite Lock Troubleshooting')
      },
    })
    await h.controller.start()
    await h.controller.send('Why does SQLite say database is locked?')
    await Promise.resolve()
    await Promise.resolve()
    expect(calls).toEqual([
      { apiKeyId: 'key-a', userMessage: 'Why does SQLite say database is locked?', assistantMessage: 'Answer' },
    ])
    expect(h.controller.snapshot.currentConversation?.title).toBe('SQLite Lock Troubleshooting')
    expect(h.controller.snapshot.currentConversation?.titleSource).toBe('generated')

    // Second turn in the same conversation should not regenerate title.
    await h.controller.send('Follow-up question')
    await Promise.resolve()
    expect(calls).toHaveLength(1)

    // Failure or unset keeps the local fallback title without surfacing an error.
    const failing = harness({ generateTitle: () => Promise.reject(new Error('not configured')) })
    await failing.controller.start()
    await failing.controller.send('Keep local title')
    await Promise.resolve()
    await Promise.resolve()
    expect(failing.controller.snapshot.currentConversation?.title).toBe('Keep local title')
    expect(failing.controller.snapshot.currentConversation?.titleSource).toBe('fallback')
    expect(failing.controller.snapshot.storageError).toBeNull()

    // Deferred title (e.g. bare greeting) stays fallback and retries on a later turn.
    let attempt = 0
    const deferredTitle = harness({
      generateTitle: () => {
        attempt += 1
        return Promise.resolve(attempt === 1 ? null : 'Postgres Migration Plan')
      },
    })
    await deferredTitle.controller.start()
    await deferredTitle.controller.send('hi')
    await Promise.resolve()
    await Promise.resolve()
    expect(deferredTitle.controller.snapshot.currentConversation?.title).toBe('hi')
    expect(deferredTitle.controller.snapshot.currentConversation?.titleSource).toBe('fallback')

    await deferredTitle.controller.send('Help me plan a Postgres migration')
    await Promise.resolve()
    await Promise.resolve()
    expect(attempt).toBe(2)
    expect(deferredTitle.controller.snapshot.currentConversation?.title).toBe('Postgres Migration Plan')
    expect(deferredTitle.controller.snapshot.currentConversation?.titleSource).toBe('generated')
  })
  test('late generated title never overwrites a manual rename', async () => {
    const pendingTitle = deferred<string | null>()
    const h = harness({ generateTitle: () => pendingTitle.promise })
    await h.controller.start()
    await h.controller.send('Original prompt')
    const id = h.controller.snapshot.currentConversationId!
    await h.controller.rename(id, 'My Manual Title')
    pendingTitle.resolve('Late Generated Title')
    await Promise.resolve()
    await Promise.resolve()
    expect(h.controller.snapshot.currentConversation?.title).toBe('My Manual Title')
    expect(h.controller.snapshot.currentConversation?.titleSource).toBe('manual')
  })
  test('retry, regenerate and edit trigger auto title when still using fallback title', async () => {
    // First turn fails, then retry succeeds -> auto title runs.
    const retryCalls: string[] = []
    const retryHarness = harness({
      script: (_signal, index) => {
        if (index === 0) return [{ type: 'error', message: 'transient upstream failure' }]
        return [complete('Recovered')]
      },
      generateTitle: (input) => {
        retryCalls.push(input.userMessage)
        return Promise.resolve('Recovered Retry Title')
      },
    })
    await retryHarness.controller.start()
    await retryHarness.controller.send('Retry me')
    expect(retryCalls).toEqual([])
    expect(retryHarness.controller.snapshot.currentConversation?.titleSource).toBe('fallback')

    await retryHarness.controller.retry()
    await Promise.resolve()
    await Promise.resolve()
    expect(retryCalls).toEqual(['Retry me'])
    expect(retryHarness.controller.snapshot.currentConversation?.title).toBe('Recovered Retry Title')
    expect(retryHarness.controller.snapshot.currentConversation?.titleSource).toBe('generated')

    // First turn defers title, then editing the user message triggers auto title with the edited text.
    let editAttempt = 0
    const editCalls: string[] = []
    const editHarness = harness({
      generateTitle: (input) => {
        editAttempt += 1
        editCalls.push(input.userMessage)
        return Promise.resolve(editAttempt === 1 ? null : 'Edited Topic Title')
      },
    })
    await editHarness.controller.start()
    await editHarness.controller.send('hi')
    await Promise.resolve()
    await Promise.resolve()
    expect(editHarness.controller.snapshot.currentConversation?.titleSource).toBe('fallback')

    const userMsgId = editHarness.controller.snapshot.currentConversation!.messages[0].id
    await editHarness.controller.edit(userMsgId, 'Explain Raft consensus')
    await Promise.resolve()
    await Promise.resolve()
    expect(editCalls).toEqual(['hi', 'Explain Raft consensus'])
    expect(editHarness.controller.snapshot.currentConversation?.title).toBe('Edited Topic Title')
    expect(editHarness.controller.snapshot.currentConversation?.titleSource).toBe('generated')
  })
})
