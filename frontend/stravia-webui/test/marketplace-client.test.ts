import { afterEach, expect, test } from 'bun:test'
import { admin } from '../src/lib/admin-client'
import { pluginNeedsReload } from '../src/lib/plugin-sync'

const originalFetch = globalThis.fetch
const input = { source_id: 'source', release_id: 1, vendor_id: 'vendor', version: '1.0.0', catalog_sha256: 'digest' }

afterEach(() => {
  globalThis.fetch = originalFetch
})

test('binary upload preserves raw bytes and compression across the SDK transport', async () => {
  const bytes = Uint8Array.from([40, 181, 47, 253, 0, 255])
  globalThis.fetch = ((_: unknown, init?: RequestInit) => {
    expect(new Headers(init?.headers).get('content-type')).toBe('application/zstd')
    expect(new Uint8Array(init?.body as ArrayBuffer)).toEqual(bytes)
    return Promise.resolve(Response.json({ data: { id: 'preview' } }))
  }) as typeof fetch
  expect((await admin.vendorPlugins.import(new File([bytes], 'test.wasm.zst'))).id).toBe('preview')
})

test('only explicit non-conflict rejections allow reuse of a plugin baseline', () => {
  for (const error of [
    new SyntaxError(),
    new Error(),
    null,
    undefined,
    { status: 503 },
    { status: 409, commit_state: 'none' },
    { commit_state: 'partial' },
    { commit_state: 'unknown' },
  ])
    expect(pluginNeedsReload(error)).toBe(true)
  expect(pluginNeedsReload({ status: 422, commit_state: 'none' })).toBe(false)
})

test('pending automatic updates require a complete, unique list of vendor IDs', async () => {
  const market = { sources: [], entries: [], bundled: [], refreshing: false, update_count: 0, auto_updates: [] }
  for (const pending_auto_updates of [undefined, null, false, [''], ['vendor', 'vendor'], [42]]) {
    globalThis.fetch = (() =>
      Promise.resolve(Response.json({ data: { ...market, pending_auto_updates } }))) as unknown as typeof fetch
    const error = await admin.pluginMarketplace.get().then(
      () => undefined,
      (error: unknown) => error,
    )
    expect(error).toBeInstanceOf(Error)
  }
})

test('empty and partial 200 responses are not plugin baselines', async () => {
  for (const data of ['', '{}', '{"data":null}', '{"data":[{}]}', '{"data":{"sources":[]}}']) {
    globalThis.fetch = (() =>
      Promise.resolve(
        new Response(data, { headers: { 'content-type': 'application/json' } }),
      )) as unknown as typeof fetch
    for (const read of [admin.pluginSources.list, admin.pluginMarketplace.get, admin.vendorPlugins.list]) {
      const failure = await read().then(
        () => undefined,
        (error: unknown) => error,
      )
      expect(failure).toBeInstanceOf(Error)
    }
  }
})

test('preparation parses split SSE events', async () => {
  globalThis.fetch = (() => {
    const encoder = new TextEncoder()
    const body = new ReadableStream({
      start(controller) {
        for (const chunk of [
          '\uFEFFevent: progress\r',
          '\ndata: {"stage":"down',
          'load",\r',
          '\ndata: "received":3,"total":4}\r\n\r',
          '\nevent: preview\rdata: {"id":"preview"}\r\r',
        ]) {
          controller.enqueue(encoder.encode(chunk))
        }
        controller.close()
      },
    })
    return Promise.resolve(new Response(body, { headers: { 'content-type': 'text/event-stream' } }))
  }) as unknown as typeof fetch
  const progress: unknown[] = []
  const preview = await admin.pluginMarketplace.prepareInstall(input, (value) => progress.push(value))
  expect(preview.id).toBe('preview')
  expect(progress).toEqual([{ stage: 'download', received: 3, total: 4 }])
})

test('preparation rejects an unterminated preview without replaying the POST', async () => {
  for (const ending of ['', '\n', '\r\n']) {
    let requests = 0
    globalThis.fetch = ((_: unknown, init?: RequestInit) => {
      requests++
      expect(init?.method).toBe('POST')
      return Promise.resolve(
        new Response(`event: preview\ndata: {"id":"preview"}${ending}`, {
          headers: { 'content-type': 'text/event-stream' },
        }),
      )
    }) as unknown as typeof fetch
    await Promise.resolve(
      expect(admin.pluginMarketplace.prepareInstall(input, () => {})).rejects.toThrow('without a preview'),
    )
    expect(requests).toBe(1)
  }
})

test('marketplace errors retain structured codes', async () => {
  globalThis.fetch = (() =>
    Promise.resolve(
      new Response(JSON.stringify({ error: { code: 'key_changed', message: 'Key changed' } }), { status: 409 }),
    )) as unknown as typeof fetch
  try {
    await admin.pluginMarketplace.get()
    throw new Error('expected failure')
  } catch (error) {
    expect((error as Error & { code: string }).code).toBe('key_changed')
    expect((error as Error).message).toBe('Key changed')
  }
})

test('stream errors preserve their code', async () => {
  globalThis.fetch = (() =>
    Promise.resolve(
      new Response('event: error\ndata: {"code":"artifact_corrupt","message":"Bad digest"}\n\n', {
        headers: { 'content-type': 'text/event-stream' },
      }),
    )) as unknown as typeof fetch
  try {
    await admin.pluginMarketplace.prepareInstall(input, () => {})
    throw new Error('expected failure')
  } catch (error) {
    expect((error as Error & { code: string }).code).toBe('artifact_corrupt')
    expect((error as Error).message).toBe('Bad digest')
  }
})

test('cancelled preparation rejects without returning a partial preview', async () => {
  const reading = Promise.withResolvers<void>()
  globalThis.fetch = ((_: unknown, init?: RequestInit) => {
    const body = new ReadableStream<Uint8Array>({
      start(stream) {
        stream.enqueue(new TextEncoder().encode('event: preview\ndata: {"id":'))
        init?.signal?.addEventListener('abort', () => stream.error(new DOMException('Aborted', 'AbortError')), {
          once: true,
        })
        reading.resolve()
      },
    })
    return Promise.resolve(new Response(body, { headers: { 'content-type': 'text/event-stream' } }))
  }) as unknown as typeof fetch
  const controller = new AbortController()
  const result = admin.pluginMarketplace.prepareInstall(input, () => {}, controller.signal)
  await reading.promise
  controller.abort()
  await Promise.resolve(expect(result).rejects.toThrow())
})
