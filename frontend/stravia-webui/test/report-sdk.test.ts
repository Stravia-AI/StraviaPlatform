import { rejects } from 'node:assert/strict'
import { afterEach, expect, test } from 'bun:test'
import { admin, capabilitiesQueryOptions } from '../src/lib/admin-client'
import { hasPermission } from '../src/lib/session-permissions'
import { localizeBackendErrorMessage } from '../src/lib/backend-error'
import { emptyStats } from '../e2e/stats-fixtures'

const originalFetch = globalThis.fetch
afterEach(() => {
  globalThis.fetch = originalFetch
})
function reply(body: string) {
  globalThis.fetch = Object.assign(
    () => Promise.resolve(new Response(body, { headers: { 'content-type': 'application/json' } })),
    { preconnect: originalFetch.preconnect },
  )
}

test('system status uses the SDK wire response and rejects an envelope or missing version', async () => {
  const calls: string[] = []
  const status = { status: 'running', version: '1.0' }
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push(`${init?.method} ${input instanceof Request ? input.url : String(input)}`)
      return Promise.resolve(Response.json(status))
    },
    { preconnect: originalFetch.preconnect },
  )
  expect(await admin.settings.status()).toEqual(status)
  expect(calls).toEqual(['GET /api/v1/status'])
  for (const value of [{ data: status }, { status: 'running' }, { ...status, error: 'private' }]) {
    reply(JSON.stringify(value))
    await rejects(admin.settings.status())
  }
})

test('permissions are scoped by project and only legacy single-admin snapshots default to full access', async () => {
  const legacy = {
    edition: 'ce' as const,
    auth_mode: 'single_admin',
    capabilities: [],
    license_status: null,
    license_tier: null,
    degraded_reason: null,
  }
  expect(hasPermission(legacy, 'platform:manage')).toBe(true)
  expect(hasPermission({ ...legacy, auth_mode: 'custom' }, 'platform:manage')).toBe(false)
  expect(hasPermission(undefined, 'platform:manage')).toBe(false)
  const scoped = capabilitiesQueryOptions('team')
  expect(scoped.queryKey).not.toEqual(capabilitiesQueryOptions().queryKey)
  expect(scoped.queryKey).not.toEqual(capabilitiesQueryOptions('another').queryKey)
  reply(JSON.stringify({ ...legacy, permissions: ['own_api_key:read'] }))
  const data = await scoped.queryFn()
  expect(hasPermission(data, 'own_api_key:read')).toBe(true)
  expect(hasPermission(data, 'api_key:read')).toBe(false)
  expect(hasPermission(data, 'observation:read')).toBe(false)
  reply(JSON.stringify({ ...legacy, permissions: [true] }))
  await rejects(scoped.queryFn())
})

test('reports reject missing or wrongly typed required values and mixed failure envelopes', async () => {
  for (const body of ['', '{}', '{"data":{}}', 'private-diagnostic']) {
    reply(body)
    await rejects(admin.capabilities.get())
    await rejects(admin.stats.overview())
    await rejects(admin.stats.projects())
  }
  const caps = {
    edition: 'ce',
    auth_mode: 'single_admin',
    capabilities: [],
    license_status: null,
    license_tier: null,
    degraded_reason: null,
  }
  for (const field of Object.keys(caps)) {
    reply(JSON.stringify({ ...caps, [field]: undefined }))
    await rejects(admin.capabilities.get())
  }
  for (const data of [
    { ...emptyStats.overview, total_requests: '0' },
    { ...emptyStats.overview, currency: {} },
    { ...emptyStats.overview, billing: undefined },
    { ...emptyStats.overview, error: 'private' },
  ]) {
    reply(JSON.stringify({ data }))
    await rejects(admin.stats.overview())
  }
  for (const value of [
    { data: [], error: 'private' },
    { data: [], TaskError: {} },
    { data: [{}] },
    { data: 'not an array' },
  ]) {
    reply(JSON.stringify(value))
    await rejects(admin.stats.projects())
  }
  reply(JSON.stringify({ data: [emptyStats.project] }))
  expect(await admin.stats.projects()).toEqual([emptyStats.project])
  reply(JSON.stringify({ data: null }))
  expect(await admin.stats.runtimeResources('hour')).toBeNull()
})

test('unrecognized diagnostics and JSON parse fragments never reach localized UI', async () => {
  reply('private-diagnostic')
  const parsed = await admin.stats.overview().catch((error: unknown) => error)
  expect(String(parsed)).not.toContain('private-diagnostic')
  for (const error of [new Error('private-diagnostic'), { code: 'unknown', message: 'private-diagnostic' }]) {
    for (const lang of ['en-US', 'zh-CN'] as const)
      expect(localizeBackendErrorMessage(error, lang)).not.toContain('private-diagnostic')
  }
})
