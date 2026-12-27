import { expect, test } from 'bun:test'
import { rejects } from 'node:assert/strict'
import { QueryClient, QueryObserver } from '@tanstack/svelte-query'
import { HostApiError } from '#lib/host/client.js'
import { needsRebase, needsVerification, snapshotStale, writeOutcome } from '#lib/resource-writes.js'
import { snapshotWriter } from '#lib/snapshot-policy.js'
import { recoverCommittedProject } from '#lib/project-commit.js'
import { pluginSync } from '#lib/plugin-sync.js'

test('transport and host errors share one commit policy, distinct from baseline invalidation', () => {
  for (const state of ['none', 'committed', 'partial', 'unknown'] as const) {
    const expected = state === 'partial' ? 'unknown' : state
    for (const status of [400, 408, 409, 503]) {
      const details = { status, commit_state: state }
      expect(writeOutcome(details)).toBe(expected)
      expect(writeOutcome(new HostApiError(status, 'failed', 'failed', details))).toBe(expected)
    }
  }
  for (const status of [400, 401, 404, 422]) expect(needsVerification({ status })).toBeFalse()
  for (const status of [0, 200, 408, 409, 500]) expect(needsVerification({ status })).toBeTrue()
  expect(writeOutcome(new TypeError('offline'))).toBe('unknown')
  expect(needsRebase({ status: 409, commit_state: 'none' })).toBeTrue()
})

test('a remounted writer waits for a new primary GET even if a secondary completes first', async () => {
  const client = new QueryClient()
  const scope = 'preferences'
  const writer = () => snapshotWriter(client, scope, { others: [['secondary']] })
  const pending = Promise.withResolvers<number>()
  const secondary = new QueryObserver(client, {
    queryKey: ['secondary'],
    initialData: 1,
    staleTime: Infinity,
    queryFn: () => Promise.resolve(2),
  })
  const stop = secondary.subscribe(() => {})
  try {
    const saving = writer().save('a', () => pending.promise)
    expect(writer().writing.has('a')).toBeTrue()
    await rejects(writer().save('a', () => Promise.resolve(1)))
    pending.reject(Object.assign(new Error('timeout'), { status: 408 }))
    await rejects(saving)
    expect(client.getQueryData(['secondary'])).toBe(2)
    client.setQueryData([scope, 'a'], 3)
    expect(writer().verifying.has('a')).toBeTrue()
    expect(writer().locked('b')).toBeFalse()
    await client.fetchQuery({ queryKey: [scope, 'a'], queryFn: () => Promise.resolve(4) })
    expect(writer().locked('a')).toBeFalse()
  } finally {
    stop()
    client.clear()
  }
})

test('an uncertain reset cannot advance the project draft or unlock via optimistic cache data', async () => {
  const client = new QueryClient()
  const queryKey = ['project', 'team']
  const observer = new QueryObserver(client, {
    queryKey,
    initialData: 1,
    staleTime: Infinity,
    retry: false,
    queryFn: () => Promise.reject<number>(new Error('offline')),
  })
  const stop = observer.subscribe(() => {})
  try {
    let advanced = false
    await recoverCommittedProject({ commit_state: 'partial' }, client, { action: 'reset', id: 'team' }, () => {
      advanced = true
    })
    expect(advanced).toBeFalse()
    client.setQueryData(queryKey, 2)
    expect(snapshotStale(client, queryKey, observer.getCurrentResult())).toBeTrue()
    await client.fetchQuery({ queryKey, queryFn: () => Promise.resolve(3) })
    expect(snapshotStale(client, queryKey, observer.getCurrentResult())).toBeFalse()
  } finally {
    stop()
    client.clear()
  }
})

test('plugin locks survive remount and reject duplicate writes but release on validation errors', async () => {
  const client = new QueryClient()
  const pending = Promise.withResolvers<void>()
  const saving = pluginSync(client).write('vendors', 'vendor', () => pending.promise)
  const remounted = pluginSync(client)
  expect(remounted.vendors.has('vendor')).toBeTrue()
  await rejects(remounted.write('vendors', 'vendor', () => Promise.resolve()))
  pending.reject(Object.assign(new Error('invalid'), { status: 422 }))
  await rejects(saving)
  expect(remounted.pending).toBeFalse()
  client.clear()
})
