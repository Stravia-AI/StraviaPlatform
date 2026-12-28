import { afterEach, expect, test } from 'bun:test'
import { rejects } from 'node:assert/strict'
import { adminRequest } from '../src/lib/admin-client'
import { adminSdk } from '../src/lib/admin-sdk'
import { apiKeyRotate, projectDelete, projectList, statsRuntimeResources } from '../src/lib/generated/admin/index'

const original = globalThis.fetch
afterEach(() => {
  globalThis.fetch = original
})

function respond(handler: (path: string) => Response) {
  globalThis.fetch = Object.assign(
    (input: RequestInfo | URL) => Promise.resolve(handler(input instanceof Request ? input.url : String(input))),
    { preconnect: original.preconnect },
  )
}

for (const method of ['POST', 'PUT', 'PATCH', 'DELETE', 'GET', 'HEAD'] as const) {
  test(`${method} on 401 renews but only safe reads replay`, async () => {
    let calls = 0
    let renewals = 0
    respond((path) => {
      if (path.endsWith('/auth/state')) {
        renewals++
        return Response.json({ authenticated: true })
      }
      if (++calls === 1) return Response.json({ code: 'unauthorized', commit_state: 'none' }, { status: 401 })
      return method === 'HEAD' ? new Response() : Response.json({ data: [] })
    })
    const request =
      method === 'POST'
        ? apiKeyRotate({ ...adminSdk, path: { api_key_id: 'sample' }, body: { key: '' } })
        : adminSdk.client.request({ method, url: '/unlisted', throwOnError: true })
    if (method === 'GET' || method === 'HEAD') {
      await request
      expect(calls).toBe(2)
    } else {
      await rejects(request, { status: 401, commit_state: 'none' })
      expect(calls).toBe(1)
    }
    expect(renewals).toBe(1)
  })
}

test('device removal does not replay after a 401', async () => {
  let attempts = 0
  respond((path) => {
    if (path.endsWith('/auth/state')) return Response.json({ authenticated: true })
    if (++attempts > 1) return Response.json({ ok: true })
    return Response.json({ code: 'unauthorized', commit_state: 'none' }, { status: 401 })
  })
  await rejects(adminRequest('DELETE', '/cli/devices/example'), { status: 401 })
  expect(attempts).toBe(1)
})

test('nullable data and bare success receipts still reject malformed values', async () => {
  respond(() => Response.json({ data: null }))
  expect((await statsRuntimeResources(adminSdk)).data.data).toBeNull()
  respond(() => Response.json({ data: false }))
  await rejects(statsRuntimeResources(adminSdk), SyntaxError)

  const remove = () => projectDelete({ ...adminSdk, path: { project_id: 'sample' } })
  respond(() => Response.json({ ok: true }))
  expect((await remove()).data.ok).toBe(true)
  for (const body of [{ ok: false }, { ok: true, error: 'failure' }, { ok: true, data: {} }]) {
    respond(() => Response.json(body))
    await rejects(remove(), SyntaxError)
  }
})

test('SDK accepts committed copies and only allows partial receipts for OAuth updates', async () => {
  const provider = { id: 'copy' }
  const request = (method: 'POST' | 'PATCH', url: string) =>
    adminSdk.client.request({ method, url, throwOnError: true })
  const copy = () => request('POST', '/providers/{provider_id}/connect-copy')
  const saved = () => request('PATCH', '/providers/{provider_id}/oauth')
  const receipt = { provider, request_id: 'request', published: true, commit_state: 'committed' }
  respond(() => Response.json({ data: receipt }))
  expect((await copy()).data).toEqual({ data: receipt })
  await rejects(projectList(adminSdk), SyntaxError)
  const partial = { provider, provider_id: provider.id, session_id: 'session', commit_state: 'partial' }
  respond(() => Response.json({ data: partial }))
  expect((await saved()).data).toEqual({ data: partial })
  for (const invalid of [
    { commit_state: 'partial' },
    { commit_state: 'unknown' },
    { task_error: {} },
    { provider: null },
  ]) {
    respond(() => Response.json({ data: { ...receipt, ...invalid } }))
    await rejects(copy(), SyntaxError)
  }
})

test('SDK rejects corrupt 200 envelopes before returning data to consumers', async () => {
  for (const key of ['error', 'code', 'commit_state', 'TaskError', 'task_error', 'taskError']) {
    respond(() => Response.json({ data: [], [key]: 'failure' }))
    await rejects(projectList(adminSdk), SyntaxError)
  }
  for (const body of [null, [], {}, { items: [] }, { data: null }]) {
    respond(() => Response.json(body))
    await rejects(projectList(adminSdk), SyntaxError)
  }
  respond(() => new Response(null, { headers: { 'Content-Length': '0' } }))
  await rejects(projectList(adminSdk), SyntaxError)
  respond(() => new Response(JSON.stringify({ data: [], error: false })))
  await rejects(projectList(adminSdk), SyntaxError)
})
