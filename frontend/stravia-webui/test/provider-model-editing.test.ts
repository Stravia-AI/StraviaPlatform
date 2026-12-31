import { describe, expect, test } from 'bun:test'
import { indexRpmLimits, setRpmLimit } from '../src/lib/rpm'
import { ProviderModelEditingController, setModelLimit } from '../src/lib/provider-model-editing'
import { buildProviderModelChanges, emptyPriceForm } from '../src/lib/components/price-form'
import { buildProviderModelMetadataJson } from '../src/lib/components/provider-model-form'
import type {
  ProviderModelEditingApi,
  ProviderModelEditingDeps,
  ProviderModelEditingOperation,
} from '../src/lib/provider-model-editing'
import type { PreparedProviderModel, ProviderModelDetail } from '../src/lib/types'

test('RPM edits isolate providers and worker engines sharing a model', () => {
  const provider = { provider_id: 'p', model: 'm', rpm_limit: 8, worker_id: null }
  const worker = { provider_id: '', worker_id: 'p', worker_engine_id: 'a', model: 'm', rpm_limit: 9 }
  const other = { ...worker, worker_engine_id: 'b', rpm_limit: 10 }
  const all = [provider, worker, other, { ...provider, provider_id: 'q' }, { ...provider, model: 'n' }]
  expect(indexRpmLimits(all, { provider_id: 'p' }).get('m')).toBe(8)
  expect(indexRpmLimits(all, { provider_id: '' }).size).toBe(0)
  for (const item of [provider, worker, other]) {
    expect(indexRpmLimits(all, item).get('m')).toBe(item.rpm_limit)
    const changed = setRpmLimit(all, item, 17)
    expect(changed).toEqual(all.map((row) => (row === item ? { ...item, rpm_limit: 17 } : row)))
    const cleared = setRpmLimit(changed, item, null)
    expect(cleared).toEqual(all.filter((row) => row !== item))
    expect(setRpmLimit(cleared, item, 12)).toEqual([...cleared, { ...item, rpm_limit: 12 }])
  }
})

function detail(id = 'A', revision = 1): ProviderModelDetail {
  return {
    id,
    route_purposes: ['inference'],
    revision,
    available: true,
    source_kind: 'manual',
    pinned_fields: [],
    restorable_fields: [],
    snapshot_state: { type: 'edited', source: null },
    selection_policy: 'auto',
    metadata: { id, name: `confirmed ${id}` },
    extensions: {},
    created_at: '',
    updated_at: '',
  }
}
function harness(overrides: Partial<ProviderModelEditingDeps> = {}, api: Partial<ProviderModelEditingApi> = {}) {
  const errors: Array<{ error: unknown; phase: string }> = []
  const writes: unknown[][] = []
  const navigations: Array<string | undefined> = []
  const refreshes: ProviderModelEditingOperation[] = []
  const successes: ProviderModelEditingOperation[] = []
  const controller = new ProviderModelEditingController({
    api: {
      model: (_provider, id) => Promise.resolve(detail(id)),
      prepareModel: (_provider, id) =>
        Promise.resolve({
          id,
          metadata: { name: 'prepared' },
          extensions: {},
          snapshot_state: { type: 'imported', source: { type: 'canonical', model_id: 'vendor/template' }, pinned: [] },
        }),
      createManualModel: (...args) => {
        writes.push(args)
        return Promise.resolve(detail(args[1], 1))
      },
      updateModel: (...args) => {
        writes.push(args)
        return Promise.resolve(detail(args[1], args[3] + 1))
      },
      updateModelSelection: (...args) => {
        writes.push(args)
        return Promise.resolve({ ...detail(args[1], args[3] + 1), available: false, selection_policy: args[2] })
      },
      restoreModelSync: (...args) => {
        writes.push(args)
        return Promise.resolve(detail(args[1], args[3] + 1))
      },
      deleteManualModel: (...args) => {
        writes.push(args)
        return Promise.resolve()
      },
      ...api,
    },
    navigate: (id) => {
      navigations.push(id)
      return Promise.resolve()
    },
    refresh: (operation) => {
      refreshes.push(operation)
      return Promise.resolve()
    },
    onSuccess: (operation) => {
      successes.push(operation)
    },
    onError: (error, phase) => {
      errors.push({ error, phase })
    },
    settleEditor: () => Promise.resolve(),
    ...overrides,
  })
  return { controller, errors, writes, navigations, refreshes, successes }
}

describe('provider model editing', () => {
  test('limits are edited and pinned independently, including explicit unknown', () => {
    const initial = { limit: { context: 200_000, output: 96_000 } }
    const draft: { limit: { context: number; output: number | null } } = structuredClone(initial)
    const cost = emptyPriceForm()
    const changes = (key: string) => buildProviderModelChanges(initial, draft, cost, cost, new Set([key])).changes
    setModelLimit(draft, 'output', '')
    expect(draft.limit).toEqual({ context: 200_000, output: null })
    expect(changes('limit.output')).toEqual({ 'limit.output': null })
    setModelLimit(draft, 'output', '96000')
    expect(changes('limit.output')).toEqual({ 'limit.output': 96_000 })
    setModelLimit(draft, 'context', '160000')
    expect(draft.limit).toEqual({ context: 160_000, output: 96_000 })
    expect(changes('limit.context')).toEqual({ 'limit.context': 160_000 })
    for (const output of [0, -1, 1.5]) {
      draft.limit.output = output
      expect(buildProviderModelChanges(initial, draft, cost, cost, new Set()).errors).toHaveLength(1)
      expect(buildProviderModelMetadataJson('model', draft, cost).json).toBeNull()
    }
  })

  test('restore requests only the output field', async () => {
    const { controller, writes } = harness()
    await controller.select('provider', 'A')
    controller.restore(['limit.output'])
    expect(writes).toEqual([['provider', 'A', ['limit.output'], 1]])
  })
  for (const failure of [
    new TypeError('offline'),
    Object.assign(new Error('timeout'), { status: 408 }),
    Object.assign(new Error('conflict'), { status: 409 }),
    Object.assign(new Error('unavailable'), { status: 503 }),
    Object.assign(new Error('unknown'), { commit_state: 'unknown' }),
  ]) {
    test(`uncertain model write requires readback: ${JSON.stringify(failure)}`, async () => {
      let attempts = 0
      const { controller } = harness(
        {
          refresh: () => {
            return Promise.reject(new Error('offline'))
          },
        },
        {
          updateModelSelection: () => {
            attempts++
            return Promise.reject(failure)
          },
        },
      )
      await controller.select('provider', 'A')
      await controller.changeSelection('force_disabled')
      await controller.changeSelection('force_disabled')
      expect(attempts).toBe(1)
      expect(controller.snapshot.refreshError).toBeDefined()
    })
  }
  test('a late save still handles refresh rejection after disposal', async () => {
    const saving = Promise.withResolvers<ProviderModelDetail>()
    const { controller } = harness(
      { refresh: () => Promise.reject(new Error('offline')) },
      { updateModelSelection: () => saving.promise },
    )
    await controller.select('provider', 'A')
    const finished = controller.changeSelection('force_disabled')
    controller.dispose()
    saving.resolve(detail('A', 2))
    await finished
    expect(controller.snapshot.detail).toBeUndefined()
  })
  test('committed policy change retries only reads and advances the same editor revision', async () => {
    let writes = 0
    let reads = 0
    const { controller } = harness(
      {},
      {
        model: () => {
          if (++reads === 2) return Promise.reject(new Error('read unavailable'))
          return Promise.resolve(detail('A', reads))
        },
        updateModelSelection: () => {
          writes++
          return Promise.reject(Object.assign(new Error('committed'), { commit_state: 'committed' }))
        },
      },
    )
    await controller.select('provider', 'A')
    controller.markDirty(true)
    await controller.changeSelection('force_disabled')
    expect(controller.snapshot.refreshError).toBeDefined()
    await controller.changeSelection('force_disabled')
    await controller.refresh()
    expect(writes).toBe(1)
    expect(controller.snapshot.detail?.revision).toBe(3)
    expect(controller.snapshot.specificationDirty).toBe(true)
  })

  test('late A success cannot replace B or finish its loading', async () => {
    const a = Promise.withResolvers<ProviderModelDetail>()
    const b = Promise.withResolvers<ProviderModelDetail>()
    const { controller } = harness({}, { model: (_provider, id) => (id === 'A' ? a.promise : b.promise) })
    const first = controller.select('provider', 'A')
    const second = controller.select('provider', 'B')
    expect(controller.snapshot.detail).toBeUndefined()
    a.resolve(detail('A'))
    await first
    expect(controller.snapshot.modelId).toBe('B')
    expect(controller.snapshot.loading).toBe(true)
    b.resolve(detail('B'))
    await second
    expect(controller.snapshot.detail?.id).toBe('B')
  })

  test('late rejection cannot replace B error or report stale failure', async () => {
    const a = Promise.withResolvers<ProviderModelDetail>()
    const b = Promise.withResolvers<ProviderModelDetail>()
    const { controller, errors } = harness({}, { model: (_provider, id) => (id === 'A' ? a.promise : b.promise) })
    const first = controller.select('provider', 'A')
    const second = controller.select('provider', 'B')
    const currentError = new Error('B failed')
    b.reject(currentError)
    await second
    a.reject(new Error('A failed'))
    await first
    expect(controller.snapshot.readError).toBe(currentError)
    expect(controller.snapshot.loading).toBe(false)
    expect(errors).toEqual([{ error: currentError, phase: 'read' }])
  })

  test('stale rejection does not stop a newer read still loading', async () => {
    const a = Promise.withResolvers<ProviderModelDetail>()
    const b = Promise.withResolvers<ProviderModelDetail>()
    const { controller, errors } = harness({}, { model: (_provider, id) => (id === 'A' ? a.promise : b.promise) })
    const first = controller.select('provider', 'A')
    const second = controller.select('provider', 'B')
    a.reject(new Error('stale'))
    await first
    expect(controller.snapshot.loading).toBe(true)
    expect(controller.snapshot.readError).toBeUndefined()
    expect(errors).toEqual([])
    b.resolve(detail('B'))
    await second
    expect(controller.snapshot.detail?.id).toBe('B')
  })

  for (const action of ['close', 'dispose'] as const) {
    test(`${action} invalidates an in-flight detail read`, async () => {
      const read = Promise.withResolvers<ProviderModelDetail>()
      const { controller, errors } = harness({}, { model: () => read.promise })
      const pending = controller.select('provider', 'A')
      controller[action]()
      read.resolve(detail())
      await pending
      expect(controller.snapshot.detail).toBeUndefined()
      expect(controller.snapshot.modelId).toBe('')
      expect(controller.snapshot.loading).toBe(false)
      expect(errors).toEqual([])
    })
  }

  test('dirty guard keeps one action; keep cancels and discard resets before acting exactly once', async () => {
    const settle = Promise.withResolvers<void>()
    const { controller } = harness({ settleEditor: () => settle.promise })
    await controller.select('provider', 'A')
    const originalMetadata = controller.snapshot.detail?.metadata
    controller.markDirty(true)
    let left = 0
    controller.requestLeave(() => {
      left += 1
    })
    controller.keepEditing()
    expect(controller.snapshot.dirty).toBe(true)
    expect(left).toBe(0)
    controller.requestLeave(() => {
      left += 1
    })
    controller.requestLeave(() => {
      left += 100
    })
    const discard = controller.confirmDiscard()
    controller.markDirty(true)
    expect(controller.snapshot.dirty).toBe(false)
    expect(controller.snapshot.detail?.metadata).not.toBe(originalMetadata)
    expect(controller.snapshot.detail?.metadata).toEqual(originalMetadata)
    expect(left).toBe(0)
    settle.resolve()
    await discard
    await controller.confirmDiscard()
    expect(left).toBe(1)
  })

  test('dirty selection cannot bypass discard and switches after confirmation', async () => {
    const { controller } = harness()
    await controller.select('provider', 'A')
    controller.markDirty(true)
    await controller.select('other-provider', 'B')
    expect(controller.snapshot.detail?.id).toBe('A')
    expect(controller.snapshot.discardOpen).toBe(true)
    await controller.confirmDiscard()
    expect(controller.snapshot.providerId).toBe('other-provider')
    expect(controller.snapshot.detail?.id).toBe('B')
  })

  test('write and its refresh lock editing, navigation, selection and duplicate writes', async () => {
    const write = Promise.withResolvers<ProviderModelDetail>()
    const refresh = Promise.withResolvers<void>()
    let count = 0
    const { controller, navigations } = harness(
      { refresh: () => refresh.promise },
      {
        updateModel: () => {
          count += 1
          return write.promise
        },
      },
    )
    await controller.select('provider', 'A')
    controller.markDirty(true)
    const saving = controller.save({ kind: 'update', changes: { name: 'changed' } })
    await controller.save({ kind: 'update', changes: { name: 'changed' } })
    await controller.changeSelection('force_disabled')
    await controller.select('provider', 'B')
    controller.close()
    controller.requestLeave(() => {
      navigations.push('external')
    })
    controller.markDirty(false)
    expect(controller.snapshot.dirty).toBe(true)
    expect(controller.snapshot.modelId).toBe('A')
    expect(navigations).toEqual([])
    expect(count).toBe(1)
    write.resolve(detail('A', 2))
    await Promise.resolve()
    await Promise.resolve()
    expect(controller.snapshot.busy).toBe(true)
    controller.markDirty(true)
    expect(controller.snapshot.dirty).toBe(false)
    controller.close()
    refresh.resolve()
    await saving
    expect(controller.snapshot.busy).toBe(false)
    expect(controller.snapshot.detail?.revision).toBe(2)
  })

  test('availability preserves metadata identity and outstanding specification edits', async () => {
    const { controller, writes } = harness()
    await controller.select('provider', 'A')
    const metadata = controller.snapshot.detail?.metadata
    controller.markDirty(true)
    await controller.changeSelection('force_disabled')
    expect(controller.snapshot.detail?.metadata).toBe(metadata)
    expect(controller.snapshot.dirty).toBe(true)
    expect(controller.snapshot.detail?.selection_policy).toBe('force_disabled')
    expect(controller.snapshot.detail?.available).toBe(false)
    await controller.save({ kind: 'update', changes: { name: 'unsaved specification' } })
    expect(writes[1]).toEqual(['provider', 'A', { name: 'unsaved specification' }, 2])
  })

  test('saving one section does not clear the other section’s unsaved changes', async () => {
    const { controller } = harness()
    await controller.select('provider', 'A')
    controller.markDirty(true)
    controller.markRpmDirty(true)
    await controller.save({ kind: 'update', changes: { name: 'Saved' } })
    controller.close()
    expect(controller.snapshot.discardOpen).toBe(true)
    controller.keepEditing()
    controller.markRpmDirty(false)
    expect(controller.snapshot.dirty).toBe(false)

    controller.markDirty(true)
    controller.markRpmDirty(true)
    controller.markRpmDirty(false)
    controller.close()
    expect(controller.snapshot.discardOpen).toBe(true)
    await controller.confirmDiscard()
    await controller.select('provider', 'B')
    expect(controller.snapshot.dirty).toBe(false)
  })

  test('explicit rejection retains confirmed detail and dirty state', async () => {
    const failure = Object.assign(new Error('conflict'), { status: 409, commit_state: 'none' })
    const { controller, errors, refreshes } = harness({}, { updateModel: () => Promise.reject(failure) })
    await controller.select('provider', 'A')
    const confirmed = controller.snapshot.detail
    controller.markDirty(true)
    await controller.save({ kind: 'update', changes: { name: 'changed' } })
    expect(controller.snapshot.detail).toBe(confirmed)
    expect(controller.snapshot.dirty).toBe(true)
    expect(controller.snapshot.busy).toBe(false)
    expect(refreshes).toEqual([])
    expect(errors).toEqual([{ error: failure, phase: 'write' }])
  })

  test('restore waits for discard then writes the current confirmed revision', async () => {
    const { controller, writes, successes } = harness()
    await controller.select('provider', 'A')
    controller.markDirty(true)
    controller.restore(['cost.input'])
    expect(writes).toEqual([])
    controller.keepEditing()
    expect(controller.snapshot.dirty).toBe(true)
    controller.restore(['cost.input'])
    await controller.confirmDiscard()
    expect(writes).toEqual([['provider', 'A', ['cost.input'], 1]])
    expect(controller.snapshot.detail?.revision).toBe(2)
    expect(controller.snapshot.dirty).toBe(false)
    expect(successes).toEqual(['restore'])
  })

  test('restore is a no-op without pinned fields or before a manual model is created', async () => {
    const { controller, writes } = harness()
    await controller.select('provider', 'A')
    controller.restore([])
    expect(writes).toEqual([])
    expect(await controller.prepareManual('provider', 'vendor/template', [])).toBe(true)
    controller.restore(['cost.input'])
    expect(writes).toEqual([])
  })

  test('refresh failure is partial success and retry never repeats the write', async () => {
    const failure = new Error('refresh unavailable')
    let refreshCount = 0
    const { controller, writes, errors, successes } = harness({
      refresh: () => {
        refreshCount += 1
        return refreshCount === 1 ? Promise.reject(failure) : Promise.resolve()
      },
    })
    await controller.select('provider', 'A')
    controller.markDirty(true)
    await controller.save({ kind: 'update', changes: { name: 'changed' } })
    expect(controller.snapshot.detail?.revision).toBe(2)
    expect(controller.snapshot.dirty).toBe(false)
    expect(controller.snapshot.refreshError).toBe(failure)
    expect(successes).toEqual(['save'])
    expect(errors).toEqual([{ error: failure, phase: 'refresh' }])
    await controller.refresh()
    expect(writes).toEqual([['provider', 'A', { name: 'changed' }, 1]])
    expect(refreshCount).toBe(2)
    expect(controller.snapshot.refreshError).toBeUndefined()
  })

  test('an unknown creation confirmed absent preserves the draft and allows explicit submission', async () => {
    let writes = 0
    let reads = 0
    const missing = Object.assign(new Error('missing'), { status: 404, code: 'PROVIDER_MODEL_NOT_FOUND' })
    const { controller } = harness(
      {},
      {
        createManualModel: () =>
          ++writes === 1 ? Promise.reject(new TypeError('offline')) : Promise.resolve(detail('template')),
        model: () => Promise.reject(++reads === 1 ? new Error('read failed') : missing),
      },
    )
    await controller.prepareManual('provider', 'vendor/template', [])
    controller.markDirty(true)
    const draft = controller.snapshot.detail
    const submission = { kind: 'create' as const, metadataJson: '{"name":"My draft"}' }
    await controller.save(submission)
    expect(controller.snapshot.refreshError).toBeDefined()
    await controller.refresh()
    expect(controller.snapshot.refreshError).toBeUndefined()
    expect(controller.snapshot.writeError).toBeDefined()
    expect(controller.snapshot.detail).toBe(draft)
    expect(controller.snapshot.dirty).toBe(true)
    expect(controller.snapshot.draft).toBe(true)
    expect(writes).toBe(1)
    await controller.save(submission)
    expect(writes).toBe(2)
    expect(controller.snapshot.draft).toBe(false)
    expect(controller.snapshot.writeError).toBeUndefined()
  })

  for (const scenario of ['existing', 'committed', 'other-404', 'wrong-status']) {
    test(`readback must not allow replay: ${scenario}`, async () => {
      let writes = 0
      let reads = 0
      const write = () => {
        writes++
        return Promise.reject(
          Object.assign(new Error('write failed'), {
            commit_state: scenario === 'committed' ? 'committed' : 'unknown',
          }),
        )
      }
      const missing = Object.assign(new Error('missing'), {
        status: scenario === 'wrong-status' ? 500 : 404,
        code: scenario === 'other-404' ? 'HTTP_404' : 'PROVIDER_MODEL_NOT_FOUND',
      })
      const { controller } = harness(
        {},
        {
          createManualModel: write,
          updateModel: write,
          model: () => (scenario === 'existing' && ++reads === 1 ? Promise.resolve(detail()) : Promise.reject(missing)),
        },
      )
      if (scenario === 'existing') await controller.select('provider', 'A')
      else await controller.prepareManual('provider', 'vendor/template', [])
      const submit = () =>
        scenario === 'existing'
          ? controller.save({ kind: 'update', changes: { name: 'Edit' } })
          : controller.save({ kind: 'create', metadataJson: '{}' })
      await submit()
      expect(controller.snapshot.refreshError).toBe(missing)
      await submit()
      expect(writes).toBe(1)
    })
  }

  test('manual prepare carries template and captured provider into creation and closes draft drawer', async () => {
    const { controller, writes, navigations } = harness()
    expect(await controller.prepareManual('provider', 'vendor/template', [])).toBe(true)
    expect(controller.snapshot.modelId).toBe('template')
    expect(controller.snapshot.draft).toBe(true)
    expect(controller.snapshot.drawerOpen).toBe(true)
    controller.markDirty(true)
    await controller.save({ kind: 'create', metadataJson: '{"name":"manual"}' })
    expect(writes).toEqual([['provider', 'template', '{"name":"manual"}', 'vendor/template']])
    expect(controller.snapshot.draft).toBe(false)
    expect(controller.snapshot.drawerOpen).toBe(false)
    expect(navigations).toEqual(['template'])
  })

  test('closing preparation prevents late draft and navigation resurrection', async () => {
    const prepared = Promise.withResolvers<PreparedProviderModel>()
    const { controller, navigations } = harness({}, { prepareModel: () => prepared.promise })
    const pending = controller.prepareManual('provider', 'vendor/template', [])
    controller.close()
    prepared.resolve({ id: 'template', metadata: {}, extensions: {}, snapshot_state: { type: 'edited', source: null } })
    expect(await pending).toBe(false)
    expect(controller.snapshot.detail).toBeUndefined()
    expect(controller.snapshot.preparing).toBe(false)
    expect(navigations).toEqual([undefined])
  })

  test('manual entry selecting an existing ID retains saved metadata and writes its authoritative revision', async () => {
    const existing = { ...detail('template', 17), metadata: { name: 'Saved specification', limit: { context: 12000 } } }
    const { controller, writes } = harness({}, { model: () => Promise.resolve(existing) })
    expect(await controller.prepareManual('provider', 'vendor/template', ['template'])).toBe(true)
    expect(controller.snapshot.draft).toBe(false)
    expect(controller.snapshot.detail?.metadata).toBe(existing.metadata)
    expect(controller.snapshot.detail?.metadata.name).toBe('Saved specification')
    expect(controller.snapshot.detail?.revision).toBe(17)
    await controller.save({ kind: 'update', changes: { name: 'Explicit edit' } })
    expect(writes).toEqual([['provider', 'template', { name: 'Explicit edit' }, 17]])
  })

  test('failed preparation keeps inventory selected and a corrected template can create a new draft', async () => {
    const failure = new Error('template removed')
    const { controller, errors } = harness(
      {},
      {
        prepareModel: (_provider, id) =>
          id === 'missing'
            ? Promise.reject(failure)
            : Promise.resolve({
                id,
                metadata: { name: 'Replacement' },
                extensions: {},
                snapshot_state: { type: 'edited', source: null },
              }),
      },
    )
    expect(await controller.prepareManual('provider', 'vendor/missing', [])).toBe(false)
    expect(controller.snapshot.modelId).toBe('')
    expect(controller.snapshot.detail).toBeUndefined()
    expect(controller.snapshot.preparing).toBe(false)
    expect(errors).toEqual([{ error: failure, phase: 'read' }])
    expect(await controller.prepareManual('provider', 'vendor/replacement', [])).toBe(true)
    expect(controller.snapshot.modelId).toBe('replacement')
    expect(controller.snapshot.detail?.metadata.name).toBe('Replacement')
    expect(controller.snapshot.draft).toBe(true)
    expect(controller.snapshot.readError).toBeUndefined()
  })

  test('manual removal cannot delete a discovered Provider Model', async () => {
    const discovered: ProviderModelDetail = { ...detail('A'), source_kind: 'discovered' }
    const { controller, writes, refreshes } = harness({}, { model: () => Promise.resolve(discovered) })
    await controller.select('provider', 'A')
    controller.requestDelete()
    await controller.delete()
    expect(controller.snapshot.detail).toBe(discovered)
    expect(controller.snapshot.modelId).toBe('A')
    expect(writes).toEqual([])
    expect(refreshes).toEqual([])
  })

  test('delete success cannot resurrect detail when refresh and navigation both fail', async () => {
    const refreshError = new Error('refresh')
    const navigationError = new Error('navigation')
    const { controller, writes, errors } = harness({
      refresh: () => Promise.reject(refreshError),
      navigate: () => Promise.reject(navigationError),
    })
    await controller.select('provider', 'A')
    controller.markDirty(true)
    controller.requestDelete()
    expect(controller.snapshot.deleteOpen).toBe(false)
    await controller.confirmDiscard()
    expect(controller.snapshot.deleteOpen).toBe(true)
    await controller.delete()
    expect(writes).toEqual([['provider', 'A']])
    expect(controller.snapshot.detail).toBeUndefined()
    expect(controller.snapshot.modelId).toBe('')
    expect(controller.snapshot.deleteOpen).toBe(false)
    expect(controller.snapshot.busy).toBe(false)
    expect(errors).toEqual([
      { error: refreshError, phase: 'refresh' },
      { error: navigationError, phase: 'navigation' },
    ])
  })
})
