import { expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { runInNewContext } from 'node:vm'

// These scripts ship concatenated. Supply only the catalog transport; no host SDK or network is needed.
function adapter(script: string, entry: string, models: unknown[], globals: object = {}) {
  const files = ['pi', 'omp'].includes(script) ? ['omp-tools', 'catalog', script] : ['catalog', script]
  const source = files
    .map((file) =>
      readFileSync(
        resolve(import.meta.dir, '../../../backend/crates/stravia-core/src/connect_client_apply', `${file}.js`),
        'utf8',
      ),
    )
    .join('\n')
  const module = source
    .replace(/^import .*;$/gm, '')
    .replace(/^export default /gm, 'const plugin = ')
    .replace(/^export /gm, '')
  return runInNewContext(`${module}\n;({ fetchStraviaCatalog, entry: ${entry} })`, {
    AbortController,
    AbortSignal,
    fetch: (url: string) => {
      expect(url).toEndWith('/v1/models')
      return Promise.resolve(Response.json({ object: 'list', data: models }))
    },
    ...globals,
  }) as {
    fetchStraviaCatalog(config: object): Promise<{ models: Record<string, unknown>[]; imageModels: object[] }>
    entry(model: object, options?: object): Record<string, unknown> | Promise<Record<string, unknown>>
  }
}

test('catalog exposes only positive model limits and adapters resolve output independently of transport fields', async () => {
  const limits = [
    [96_000, 200_000],
    [393_216, 272_000],
    [200_000, undefined],
    [undefined, 8192],
    [0, 200_000],
    [-1, undefined],
    [2.5, 1024],
  ]
  const models = limits.map(([maxOutputTokens, contextWindow], i) => ({
    id: `${i}`,
    display_name: 'Model',
    stravia: {
      purpose: 'inference',
      input_modalities: ['text'],
      max_output_tokens: maxOutputTokens,
      context_window: contextWindow,
    },
    maxTokens: 123,
    headers: { unsafe: true },
  }))
  const expected = [96_000, 272_000, 200_000, 8192, 64_000, 64_000, 1024]
  const piExpected = [96_000, 272_000, 128_000, 8192, 64_000, 64_000, 1024]
  for (const [file, entry] of [
    ['pi', 'toPiModel'],
    ['openclaw', 'toOpenClawModel'],
    ['opencode', 'toOpencodeModel'],
  ]) {
    const api = adapter(file, entry, models)
    const catalog = await api.fetchStraviaCatalog({})
    expect(catalog.models[0].maxOutputTokens).toBe(96_000)
    expect(catalog.models[1].maxOutputTokens).toBe(272_000)
    expect(catalog.models[2].maxOutputTokens).toBe(200_000)
    for (const model of catalog.models.slice(3)) expect(model).not.toHaveProperty('maxOutputTokens')
    expect(catalog.models[0]).not.toHaveProperty('headers')
    const entries = await Promise.all(catalog.models.map((model) => Promise.resolve(api.entry(model))))
    if (file === 'opencode') {
      expect(entries.map((entry) => entry.limit)).toEqual(
        expected.map((output, i) => (limits[i][1] ? { output, context: limits[i][1] } : undefined)),
      )
    } else if (file === 'pi') {
      expect(entries.map((entry) => entry.maxTokens)).toEqual(piExpected)
    } else expect(entries.map((entry) => entry.maxTokens)).toEqual(expected)
  }
  const omp = await adapter('omp', 'fetchOmpCatalog', models).entry({})
  expect((omp.models as Record<string, unknown>[]).map((entry) => entry.maxTokens)).toEqual(expected)
})

function chat(levels: unknown) {
  return {
    id: 'chat',
    display_name: 'Chat',
    stravia: { purpose: 'inference', input_modalities: ['text', 'image'], thinking: { levels, default_level: 'high' } },
  }
}

test('catalog separates chat from eligible images and keeps omp preferences local', async () => {
  const model = chat(['off', 'high'])
  const models = [
    { ...model, stravia: { ...model.stravia, capabilities: { remote_compaction: true }, headers: { unsafe: true } } },
    { id: 'plain', stravia: { purpose: 'inference', input_modalities: ['text'] }, imageCountBudget: 999 },
    { id: 'direct', stravia: { purpose: 'image_generation' } },
    { id: 'invalid', stravia: { purpose: 'image_generation', capabilities: { image_generation_tool: 1 } } },
    { id: 'tool', stravia: { purpose: 'image_generation', capabilities: { image_generation_tool: true } } },
    { id: 'other', stravia: { purpose: 'embedding', capabilities: { image_generation_tool: true } } },
  ]
  const api = adapter('deepseek_harness', 'toDshModelInfo', models)
  const catalog = await api.fetchStraviaCatalog({})
  expect(catalog.models.map((m) => m.id)).toEqual(['chat', 'plain'])
  expect(catalog.imageModels).toEqual([{ id: 'tool', name: 'tool' }])
  expect(catalog.models[0]).not.toHaveProperty('headers')
  expect(catalog.models[0]).not.toHaveProperty('preferWebsockets')
  expect(await api.entry(catalog.models[0])).toHaveProperty('reasoning', {
    efforts: [{ id: 'high', name: 'high' }],
    defaultEffort: 'high',
  })
  const omp = await adapter('omp', 'fetchOmpCatalog', models).entry({})
  const [vision, plain] = omp.models as object[]
  expect(vision).toHaveProperty('imageCountBudget', 20)
  expect(vision).toHaveProperty('remoteCompaction', { enabled: true, v2StreamingEnabled: true })
  expect(vision).toHaveProperty('thinking', { mode: 'effort', efforts: ['high'], defaultLevel: 'high' })
  expect(plain).toHaveProperty('preferWebsockets', true)
  expect(plain).not.toHaveProperty('imageCountBudget')
  expect(plain).not.toHaveProperty('remoteCompaction')
})

test('pi registers and refreshes exact thinking levels with Responses wire values', async () => {
  const models = [chat(['low', 'high', 'max'])]
  let calls = 0
  const api = adapter('pi', 'plugin', models, {
    fetch: () => {
      calls++
      return Response.json({ data: models })
    },
    process: { env: {} },
    piHomedir: () => '/',
    resolve,
    readConfigFile: () =>
      JSON.stringify({ host: 'https://example.invalid', apiKey: 'fixture', webSearch: false, imageGeneration: false }),
    URL,
  })
  type Provider = { models: object[]; refreshModels(context?: { allowNetwork: boolean }): Promise<object[]> }
  const providers: Provider[] = []
  await api.entry({ registerProvider: (_name: string, provider: Provider) => providers.push(provider) })
  const [provider] = providers
  expect(await provider.refreshModels({ allowNetwork: false })).toBeUndefined()
  expect(calls).toBe(1)
  expect((await provider.refreshModels({ allowNetwork: true }))[0]).toHaveProperty('id', 'chat')
  expect(calls).toBe(2)
  const sparse = { off: null, minimal: null, low: 'low', medium: null, high: 'high', xhigh: null, max: 'max' }
  expect(provider.models[0]).toHaveProperty('thinkingLevelMap', sparse)
  const toggle = { ...sparse, low: null, max: null, off: 'none' }
  for (const [levels, expected] of [
    [['off', 'low', 'high', 'max'], { ...sparse, off: 'none' }],
    [['low', 'medium', 'high', 'xhigh'], { ...sparse, medium: 'medium', xhigh: 'xhigh', max: null }],
    [['off', 'high'], toggle],
    [['none', 'high'], { ...toggle, off: null }],
    [[' off ', 'HIGH', 'high', 'custom', 1, null], toggle],
    [
      ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'],
      { ...sparse, off: 'none', minimal: 'minimal', medium: 'medium', xhigh: 'xhigh' },
    ],
  ]) {
    models[0] = chat(levels)
    expect((await provider.refreshModels())[0]).toHaveProperty('thinkingLevelMap', expected)
  }
  for (const mode of ['budget', '', null, 1, 'effort']) {
    models[0] = chat(['off', 'high'])
    Object.assign(models[0].stravia.thinking, { mode })
    const [refreshed] = await provider.refreshModels()
    expect(refreshed).toHaveProperty('reasoning', mode === 'effort')
    if (mode === 'effort') expect(refreshed).toHaveProperty('thinkingLevelMap', toggle)
    else expect(refreshed).not.toHaveProperty('thinkingLevelMap')
  }
  for (const levels of [undefined, null, 3, {}, [], 'low', ['off'], ['custom']]) {
    models[0] = chat(levels)
    const [plain] = await provider.refreshModels()
    expect(plain).toHaveProperty('reasoning', false)
    expect(plain).not.toHaveProperty('thinkingLevelMap')
  }
})

test('omp reports failed startup discovery and fetches again after session_start', async () => {
  let calls = 0
  const api = adapter('omp', 'plugin', [], {
    process: { env: {} },
    homedir: () => '/',
    resolve,
    readConfigFile: () =>
      JSON.stringify({ host: 'https://example.invalid', apiKey: 'fixture', webSearch: false, imageGeneration: false }),
    URL,
    fetch: () => (++calls === 1 ? new Response(null, { status: 503 }) : Response.json({ data: [chat(['high'])] })),
  })
  let discover!: () => Promise<object[]>
  let start!: () => void
  await api.entry({
    registerProvider(_name: string, provider: { fetchDynamicModels: typeof discover }) {
      discover = provider.fetchDynamicModels
    },
    on(name: string, handler: (event: object, ctx: object) => void) {
      if (name === 'session_start') start = () => handler({}, { ui: { notify() {} } })
    },
  })
  expect(await discover().catch((error: Error) => error.message)).toContain('HTTP 503')
  start()
  expect((await discover())[0]).toHaveProperty('id', 'chat')
  expect(calls).toBe(2)
})

async function failedPi(
  fetch: (url: string, options: RequestInit) => Response | Promise<Response>,
  { webSearch = true, imageGeneration = false } = {},
) {
  type Provider = {
    models: object[]
    refreshModels(context?: { signal?: AbortSignal; allowNetwork?: boolean }): Promise<object[] | undefined>
    streamSimple(model: object, context: object, options: object): { fetch: typeof globalThis.fetch }
  }
  const providers: Provider[] = []
  const handlers = new Map<string, (event: object, ctx: object) => void>()
  const timers = new Map<object, () => Promise<void>>()
  const delays: number[] = []
  const tools: { name: string }[] = []
  const notices: string[] = []
  const api = adapter('pi', 'plugin', [], {
    process: { env: {} },
    piHomedir: () => '/',
    resolve,
    readConfigFile: () =>
      JSON.stringify({ host: 'https://example.invalid', apiKey: 'fixture', webSearch, imageGeneration }),
    URL,
    Headers,
    getApiProvider: () => ({ streamSimple: (_model: object, _context: object, options: object) => options }),
    fetch,
    setTimeout(run: () => Promise<void>, delay: number) {
      const timer = { unref: () => delays.push(delay) }
      timers.set(timer, run)
      return timer
    },
    clearTimeout: (timer: object) => timers.delete(timer),
  })
  await api.entry({
    registerTool: (tool: { name: string }) => tools.push(tool),
    getAllTools: () => tools,
    getActiveTools: () => tools.map((tool) => tool.name),
    registerProvider: (_name: string, provider: Provider) => providers.push(provider),
    on: (name: string, handler: (event: object, ctx: object) => void) => handlers.set(name, handler),
  })
  expect(tools.map((tool) => tool.name)).toEqual(webSearch ? ['web_search'] : [])
  expect(providers[0].models).toEqual([])
  expect(timers.size).toBe(0)
  const emit = (name: string) =>
    handlers.get(name)?.({}, { ui: { notify: (message: string) => notices.push(message) } })
  emit('session_start')
  function tick() {
    expect(timers.size).toBe(1)
    const [[timer, run]] = timers
    timers.delete(timer)
    return run()
  }
  return { providers, emit, tick, timers, delays, tools, notices }
}

test('pi recovers after connection refusal and startup 503 without a message or reload', async () => {
  let calls = 0
  const { providers, tick, timers, delays, emit } = await failedPi(() => {
    if (++calls === 1) throw new TypeError('connection refused')
    if (calls === 2) return Response.json({ status: 'starting' }, { status: 503 })
    return Response.json({ data: [chat(['off', 'high'])] })
  })
  emit('session_start')
  await tick()
  await tick()
  expect(delays).toEqual([1000, 2000])
  expect(timers.size).toBe(0)
  expect(providers).toHaveLength(2)
  expect(providers[1].models[0]).toHaveProperty('thinkingLevelMap.off', 'none')
  expect(await providers[1].refreshModels({ allowNetwork: false })).toBeUndefined()
  expect((await providers[1].refreshModels({ allowNetwork: true }))?.[0]).toHaveProperty('id', 'chat')
  expect(calls).toBe(4)
})

test('pi publishes shared recovery even if the host discards its refresh generation', async () => {
  let calls = 0
  const { providers, tick, timers } = await failedPi(() =>
    ++calls === 1 ? new Response(null, { status: 502 }) : Response.json({ data: [chat(['high'])] }),
  )
  const retry = tick()
  const controller = new AbortController()
  const models = await providers[0].refreshModels({ allowNetwork: true, signal: controller.signal })
  controller.abort()
  await retry
  expect(models?.[0]).toHaveProperty('id', 'chat')
  expect(providers[1]?.models[0]).toHaveProperty('id', 'chat')
  expect(calls).toBe(2)
  expect(timers.size).toBe(0)
})

test('pi commits a host-only recovery and retires the scheduled probe', async () => {
  let calls = 0
  const { providers, timers, emit } = await failedPi(() =>
    ++calls === 1 ? new Response(null, { status: 503 }) : Response.json({ data: [chat(['high'])] }),
  )
  const controller = new AbortController()
  await providers[0].refreshModels({ allowNetwork: true, signal: controller.signal })
  controller.abort()
  emit('session_start')
  expect(timers.size).toBe(0)
  expect(providers[1]?.models[0]).toHaveProperty('id', 'chat')
  await providers[1].refreshModels({ allowNetwork: true })
  expect(providers).toHaveLength(2)
  expect(calls).toBe(3)
})

test('pi retries request-local AbortError during startup and recovery', async () => {
  let calls = 0
  const { tick, providers, timers } = await failedPi(() => {
    if (++calls <= 2) throw new DOMException('request timeout', 'AbortError')
    return Response.json({ data: [chat(['high'])] })
  })
  await tick()
  await tick()
  expect(providers[1].models[0]).toHaveProperty('id', 'chat')
  expect(timers.size).toBe(0)
})

test('pi does not automatically retry denied access and honors refresh cancellation', async () => {
  let calls = 0
  let signal: AbortSignal | undefined
  const { providers, timers, emit, notices } = await failedPi((_, options) => {
    signal = options.signal!
    return ++calls === 1 ? new Response(null, { status: 403 }) : Response.json({ data: [chat(['high'])] })
  })
  emit('session_start')
  expect(notices).toHaveLength(1)
  expect(timers.size).toBe(0)
  const controller = new AbortController()
  const refresh = providers[0].refreshModels({ signal: controller.signal })
  controller.abort()
  expect(await refresh.catch((error: Error) => error.name)).toBe('AbortError')
  expect(signal?.aborted).toBe(true)
  expect(timers.size).toBe(0)
  expect(providers).toHaveLength(1)
  expect((await providers[0].refreshModels())?.[0]).toHaveProperty('id', 'chat')
})

test('pi bounds slow startup and skips the following cache-only refresh', async () => {
  let calls = 0
  const start = performance.now()
  const { providers } = await failedPi((_, { signal }) => {
    if (++calls > 1) return Response.json({ data: [chat(['high'])] })
    return new Promise((_, reject) => signal!.addEventListener('abort', () => reject(new Error('timed out'))))
  })
  expect(await providers[0].refreshModels({ allowNetwork: false })).toBeUndefined()
  expect(calls).toBe(1)
  expect(performance.now() - start).toBeLessThan(4500)
  expect((await providers[0].refreshModels({ allowNetwork: true }))?.[0]).toHaveProperty('id', 'chat')
  expect(calls).toBe(2)
})

test('pi immediately replaces an aborted flight without waiting for its transport to settle', async () => {
  let calls = 0
  const { providers } = await failedPi(() => {
    if (++calls === 1) return new Response(null, { status: 503 })
    if (calls === 2) return new Promise(() => {})
    return Response.json({ data: [chat(['high'])] })
  })
  const controller = new AbortController()
  const first = providers[0].refreshModels({ signal: controller.signal }).catch((error: Error) => error.name)
  controller.abort()
  const next = providers[0].refreshModels({ allowNetwork: true })
  expect(calls).toBe(3)
  expect(await first).toBe('AbortError')
  expect((await next)?.[0]).toHaveProperty('id', 'chat')
})

test('pi keeps the background request alive when its manual waiter cancels', async () => {
  let calls = 0
  let signal!: AbortSignal
  let finish!: (response: Response) => void
  const { providers, tick, timers, delays } = await failedPi((_, options) => {
    if (++calls === 1) return new Response(null, { status: 503 })
    signal = options.signal!
    return new Promise((resolve) => (finish = resolve))
  })
  const retry = tick()
  const controller = new AbortController()
  const manual = providers[0].refreshModels({ signal: controller.signal }).catch((error: Error) => error.name)
  controller.abort()
  expect(signal.aborted).toBe(false)
  expect(await manual).toBe('AbortError')
  finish(Response.json({ data: [chat(['high'])] }))
  await retry
  expect(calls).toBe(2)
  expect(delays).toEqual([1000])
  expect(timers.size).toBe(0)
  expect(providers[1].models[0]).toHaveProperty('id', 'chat')
})

test('pi retries 408 and 429 and restores image tools and skip headers without web search', async () => {
  let calls = 0
  const image = { id: 'img', stravia: { purpose: 'image_generation', capabilities: { image_generation_tool: true } } }
  const { providers, tick, tools } = await failedPi(
    () => {
      if (++calls <= 2) return new Response(null, { status: calls === 1 ? 408 : 429 })
      return Response.json({ data: [chat(['high']), image] })
    },
    { webSearch: false, imageGeneration: true },
  )
  await tick()
  await tick()
  await providers[1].refreshModels({ allowNetwork: true })
  expect(tools.map((tool) => tool.name)).toEqual(['generate_image'])
  const baseUrl = 'https://example.invalid/v1'
  const stream = providers[1].streamSimple(
    { provider: 'stravia', baseUrl },
    {},
    { fetch: (_url: string, options: RequestInit) => new Response(null, { headers: options.headers }) },
  )
  const response = await stream.fetch(`${baseUrl}/responses`, {
    body: JSON.stringify({ tools: [{ type: 'function', name: 'generate_image' }] }),
  })
  expect(response.headers.get('X-Stravia-Skip-Injection')).toBe('media_generation.image')
})

test('pi keeps probing through a 209-second migration at a bounded rate', async () => {
  let elapsed = 0
  const { delays, tick, providers, timers } = await failedPi(() =>
    elapsed < 209_000 ? new Response(null, { status: 503 }) : Response.json({ data: [chat(['high'])] }),
  )
  while (elapsed < 209_000) {
    const delay = delays.at(-1)!
    expect(delay).toBeGreaterThanOrEqual(1000)
    expect(delay).toBeLessThanOrEqual(30_000)
    elapsed += delay
    await tick()
  }
  expect(delays.slice(-3)).toEqual([30_000, 30_000, 30_000])
  expect(providers[1].models[0]).toHaveProperty('id', 'chat')
  expect(timers.size).toBe(0)
})

test('pi cancels pending and in-flight discovery on shutdown', async () => {
  const unavailable = () => new Response(null, { status: 503 })
  const pending = await failedPi(unavailable)
  pending.emit('session_shutdown')
  expect(pending.timers.size).toBe(0)
  let signal: AbortSignal | undefined
  const active = await failedPi((_, options) => {
    if (!signal) {
      signal = options.signal!
      return unavailable()
    }
    signal = options.signal!
    return Response.json({ data: [chat(['high'])] })
  })
  const retry = active.tick()
  active.emit('session_shutdown')
  await retry
  expect(signal?.aborted).toBe(true)
  expect(active.providers).toHaveLength(1)
  expect(active.timers.size).toBe(0)
})

test('DeepSeek Harness forwards only positive integer caller limits', async () => {
  const api = adapter('deepseek_harness', 'buildResponsesPayload', [])
  expect(await api.entry({}, { maxTokens: 96_000 })).toHaveProperty('max_output_tokens', 96_000)
  for (const maxTokens of [0, -1, 2.5, undefined])
    expect(await api.entry({}, { maxTokens })).not.toHaveProperty('max_output_tokens')
})
