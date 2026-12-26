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
  const api = adapter('pi', 'plugin', models, {
    process: { env: {} },
    piHomedir: () => '/',
    resolve,
    readConfigFile: () =>
      JSON.stringify({ host: 'https://example.invalid', apiKey: 'fixture', webSearch: false, imageGeneration: false }),
    URL,
  })
  type Provider = { models: object[]; refreshModels(): Promise<object[]> }
  const providers: Provider[] = []
  await api.entry({ registerProvider: (_name: string, provider: Provider) => providers.push(provider) })
  const [provider] = providers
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

async function failedPi(fetch: (url: string, options: RequestInit) => Response) {
  type Provider = { models: object[]; refreshModels(context?: { signal: AbortSignal }): Promise<object[]> }
  const providers: Provider[] = []
  const handlers = new Map<string, (event: object, ctx: object) => void>()
  const timers = new Map<object, () => Promise<void>>()
  const delays: number[] = []
  const tools: string[] = []
  const api = adapter('pi', 'plugin', [], {
    process: { env: {} },
    piHomedir: () => '/',
    resolve,
    readConfigFile: () =>
      JSON.stringify({ host: 'https://example.invalid', apiKey: 'fixture', webSearch: true, imageGeneration: false }),
    URL,
    fetch,
    setTimeout(run: () => Promise<void>, delay: number) {
      const timer = { unref: () => delays.push(delay) }
      timers.set(timer, run)
      return timer
    },
    clearTimeout: (timer: object) => timers.delete(timer),
  })
  await api.entry({
    registerTool: ({ name }: { name: string }) => tools.push(name),
    registerProvider: (_name: string, provider: Provider) => providers.push(provider),
    on: (name: string, handler: (event: object, ctx: object) => void) => handlers.set(name, handler),
  })
  expect(tools).toEqual(['web_search'])
  expect(providers[0].models).toEqual([])
  expect(timers.size).toBe(0)
  const emit = (name: string) => handlers.get(name)?.({}, { ui: { notify() {} } })
  emit('session_start')
  function tick() {
    expect(timers.size).toBe(1)
    const [[timer, run]] = timers
    timers.delete(timer)
    return run()
  }
  return { providers, emit, tick, timers, delays }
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
  expect((await providers[1].refreshModels())[0]).toHaveProperty('id', 'chat')
  expect(calls).toBe(4)
})

test('pi shares recovery with refreshModels and leaves publication to pi', async () => {
  let calls = 0
  const { providers, tick, timers } = await failedPi(() =>
    ++calls === 1 ? new Response(null, { status: 502 }) : Response.json({ data: [chat(['high'])] }),
  )
  const retry = tick()
  const models = await providers[0].refreshModels()
  await retry
  expect(models[0]).toHaveProperty('id', 'chat')
  expect(providers).toHaveLength(1)
  expect(calls).toBe(2)
  expect(timers.size).toBe(0)
})

test('pi does not automatically retry denied access and honors refresh cancellation', async () => {
  let calls = 0
  let signal: AbortSignal | undefined
  const { providers, timers } = await failedPi((_, options) => {
    signal = options.signal!
    return ++calls === 1 ? new Response(null, { status: 403 }) : Response.json({ data: [chat(['high'])] })
  })
  expect(timers.size).toBe(0)
  const controller = new AbortController()
  const refresh = providers[0].refreshModels({ signal: controller.signal })
  controller.abort()
  expect(await refresh.catch((error: Error) => error.name)).toBe('AbortError')
  expect(signal?.aborted).toBe(true)
  expect((await providers[0].refreshModels())[0]).toHaveProperty('id', 'chat')
})

test('pi bounds retries and cancels pending and in-flight discovery on shutdown', async () => {
  const unavailable = () => new Response(null, { status: 503 })
  const exhausted = await failedPi(unavailable)
  for (let i = 0; i < 12 && exhausted.timers.size; i++) await exhausted.tick()
  expect(exhausted.delays.reduce((sum, delay) => sum + delay, 0)).toBeGreaterThan(35000)
  expect(exhausted.timers.size).toBe(0)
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
