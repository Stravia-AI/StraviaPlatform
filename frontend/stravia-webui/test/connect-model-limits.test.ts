import { expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { runInNewContext } from 'node:vm'

// These scripts ship concatenated. Supply only the catalog transport; no host SDK or network is needed.
function adapter(script: string, entry: string, models: unknown[]) {
  const source = ['catalog', script]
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
    AbortSignal,
    fetch: () => Promise.resolve(Response.json({ models })),
  }) as {
    fetchStraviaCatalog(config: object): Promise<{ models: Record<string, unknown>[] }>
    entry(model: object, options?: object): Record<string, unknown> | Promise<Record<string, unknown>>
  }
}

test('catalog exposes only positive model limits and adapters resolve output independently of transport fields', async () => {
  const limits = [
    [96_000, 200_000],
    [undefined, 8192],
    [0, 200_000],
    [-1, undefined],
    [2.5, 1024],
  ]
  const models = limits.map(([maxOutputTokens, contextWindow], i) => ({
    id: `${i}`,
    name: 'Model',
    input: ['text'],
    maxOutputTokens,
    contextWindow,
    maxTokens: 123,
    headers: { unsafe: true },
  }))
  const expected = [96_000, 8192, 64_000, 64_000, 1024]
  for (const [file, entry] of [
    ['pi', 'toPiModel'],
    ['openclaw', 'toOpenClawModel'],
    ['opencode', 'toOpencodeModel'],
  ]) {
    const api = adapter(file, entry, models)
    const catalog = await api.fetchStraviaCatalog({})
    expect(catalog.models[0].maxOutputTokens).toBe(96_000)
    for (const model of catalog.models.slice(1)) expect(model).not.toHaveProperty('maxOutputTokens')
    expect(catalog.models[0]).not.toHaveProperty('headers')
    const entries = await Promise.all(catalog.models.map((model) => Promise.resolve(api.entry(model))))
    if (file === 'opencode') {
      expect(entries.map((entry) => entry.limit)).toEqual(
        expected.map((output, i) => (limits[i][1] ? { output, context: limits[i][1] } : undefined)),
      )
    } else expect(entries.map((entry) => entry.maxTokens)).toEqual(expected)
  }
  const omp = await adapter('omp', 'fetchOmpCatalog', models).entry({})
  expect((omp.models as Record<string, unknown>[]).map((entry) => entry.maxTokens)).toEqual(expected)
})

test('DeepSeek Harness forwards only positive integer caller limits', async () => {
  const api = adapter('deepseek_harness', 'buildResponsesPayload', [])
  expect(await api.entry({}, { maxTokens: 96_000 })).toHaveProperty('max_output_tokens', 96_000)
  for (const maxTokens of [0, -1, 2.5, undefined])
    expect(await api.entry({}, { maxTokens })).not.toHaveProperty('max_output_tokens')
})
