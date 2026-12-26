import { afterEach, expect, test } from 'bun:test'
import { QueryClient } from '@tanstack/svelte-query'
import { admin } from '../src/lib/admin-client'
import {
  ruleWrites,
  customCredentialRulesQuery,
  credentialRulesQuery,
  credentialHitDetailQuery,
} from '../src/lib/credential-protection-queries'
import { customSnapshot } from '../src/lib/redaction-snapshot'
const original = globalThis.fetch
afterEach(() => {
  globalThis.fetch = original
})
const rule = {
  id: 'custom.one',
  name: 'Example',
  enabled: true,
  description: '',
  mode: 'simple' as const,
  created_at: 1,
  updated_at: 2,
}

test('rejects secret-bearing and duplicate custom rule snapshots', () => {
  for (const spec of [
    { mode: 'simple', text: 'private' },
    { mode: 'pattern', regex: 'private' },
  ]) {
    const leaked = { ...rule, spec }
    expect(() => customSnapshot([leaked])).toThrow('Incomplete custom rules')
  }
  expect(() => customSnapshot([rule, rule])).toThrow('Incomplete custom rules')
})
for (const commit_state of ['committed', 'unknown'])
  test(commit_state + ' locks the affected rule across remounts until a complete GET', async () => {
    const client = new QueryClient()
    const sync = ruleWrites(client)
    const options = customCredentialRulesQuery()
    let response = () => Response.json({ data: [rule] })
    globalThis.fetch = Object.assign(() => Promise.resolve(response()), { preconnect: original.preconnect })
    await client.fetchQuery(options)
    response = () => new Response('')
    const error = Object.assign(new Error('save failed'), { commit_state })
    expect(await sync.write(rule.id, () => Promise.reject(error)).catch((cause: unknown) => cause)).toBe(error)
    expect(ruleWrites(client).pending.has(rule.id)).toBe(true)
    expect(sync.pending.has('custom.other')).toBe(false)
    for (const body of [
      {},
      { data: [rule], error: 'private' },
      { data: [{ ...rule, error: 'private' }] },
      { data: [{ id: rule.id }] },
    ]) {
      response = () => Response.json(body)
      expect(await client.fetchQuery(customCredentialRulesQuery()).catch((cause: unknown) => cause)).toBeInstanceOf(
        Error,
      )
      expect(sync.pending.has(rule.id)).toBe(true)
    }
    response = () => Response.json({ data: [] })
    await client.fetchQuery(customCredentialRulesQuery())
    expect(sync.pending.has(rule.id)).toBe(false)
    client.clear()
  })

test('test POST uses CSRF and masked reads reject unexpected plaintext', async () => {
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => {
      if ((input instanceof Request ? input.url : input.toString()).endsWith('/test')) {
        expect(init?.method).toBe('POST')
        expect(new Headers(init?.headers).get('x-stravia-csrf')).toBe('1')
        return Promise.resolve(Response.json({ data: { matches: [] } }))
      }
      return Promise.resolve(Response.json({ data: { state: 'available', masked: false, text: 'private' } }))
    },
    { preconnect: original.preconnect },
  )
  expect(await admin.credentialProtection.test('sample')).toEqual({ matches: [] })
  expect(await admin.credentialProtection.hit('1.0', 0).catch((cause: unknown) => cause)).toEqual(
    new Error('Expected masked hit'),
  )
})

test('empty and contradictory 200 receipts never acknowledge a write', async () => {
  for (const body of [null, {}, { ok: true, data: { error: 'private' } }, { error: 'private', data: rule }]) {
    globalThis.fetch = Object.assign(() => Promise.resolve(body ? Response.json(body) : new Response('')), {
      preconnect: original.preconnect,
    })
    const api = admin.credentialProtection.customRules
    expect(await api.delete(rule.id).catch((error: unknown) => error)).toBeInstanceOf(Error)
    expect(
      await api.update(rule.id, { name: 'test', enabled: true, description: '' }).catch((error: unknown) => error),
    ).toBeInstanceOf(Error)
    expect(await admin.credentialProtection.setDisabledRules([]).catch((error: unknown) => error)).toBeInstanceOf(Error)
  }
})
test('failed verification releases submit but blocks only the affected rule', async () => {
  const client = new QueryClient()
  const sync = ruleWrites(client)
  globalThis.fetch = Object.assign(() => Promise.resolve(Response.json({ data: [rule] })), {
    preconnect: original.preconnect,
  })
  await client.fetchQuery(customCredentialRulesQuery())
  globalThis.fetch = Object.assign(() => Promise.resolve(Response.json({ data: [], error: 'private' })), {
    preconnect: original.preconnect,
  })
  const verified = Promise.withResolvers<boolean>()
  await sync.write(rule.id, () => Promise.resolve(), verified.resolve)
  expect(await verified.promise).toBe(false)
  expect(sync.pending.get(rule.id)).toBe('refresh')
  expect(sync.pending.has('create')).toBe(false)
  client.clear()
})

test('unavailable responses carrying text and malformed pages stay out of query data', async () => {
  const client = new QueryClient()
  let data: unknown = {
    state: 'unavailable',
    field: { source_type: 'user_message' },
    reason: 'missing',
    text: 'private',
  }
  globalThis.fetch = Object.assign(() => Promise.resolve(Response.json({ data })), { preconnect: original.preconnect })
  const options = credentialHitDetailQuery('1.0', 0, true)
  expect(await client.fetchQuery(options).catch((error: unknown) => error)).toBeInstanceOf(Error)
  expect(client.getQueryData(options.queryKey)).toBeUndefined()
  for (data of [{}, { items: null, next_cursor: null }, { items: [{}], next_cursor: null }]) {
    expect(await admin.credentialProtection.discoveries().catch((error: unknown) => error)).toBeInstanceOf(Error)
    expect(await admin.credentialProtection.reuses('1.0').catch((error: unknown) => error)).toBeInstanceOf(Error)
  }
  client.clear()
})

test('nested errors do not verify a builtin rule write', async () => {
  const client = new QueryClient()
  const sync = ruleWrites(client)
  const component = { id: 'part', within: 'line', optional: false }
  const builtin = {
    id: 'builtin',
    name: 'Example',
    enabled: true,
    description: '',
    target: 'token',
    regex: null,
    path: null,
    secret_group: 0,
    keywords: [],
    filter: '',
    components: [component],
    skip_report: false,
    specificity: 1,
    confidence: 'high',
  }
  let row: unknown = builtin
  globalThis.fetch = Object.assign(
    () => Promise.resolve(Response.json({ data: { rules: [row], prefilter: '', filter: '' } })),
    { preconnect: original.preconnect },
  )
  await client.fetchQuery(credentialRulesQuery())
  row = { ...builtin, error: { message: 'private' } }
  const verified = Promise.withResolvers<boolean>()
  await sync.write('builtin', () => Promise.resolve(), verified.resolve)
  expect(await verified.promise).toBe(false)
  row = { ...builtin, components: [{ ...component, task_error: { code: 'failed' } }] }
  expect(await client.fetchQuery(credentialRulesQuery()).catch((error: unknown) => error)).toBeInstanceOf(Error)
  expect(sync.pending.has('builtin')).toBe(true)
  row = builtin
  await client.fetchQuery(credentialRulesQuery())
  expect(sync.pending.has('builtin')).toBe(false)
  client.clear()
})
