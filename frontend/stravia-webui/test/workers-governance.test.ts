import { describe, expect, test } from 'bun:test'
import { decodeAdmin, isWorkerQuotaExceededError, WorkerQuotaExceededError } from '../src/lib/auth'
import type { WorkerDetailView, WorkerSummaryView } from '../src/lib/types/worker'
import {
  applyWorkerSseToDetail,
  applyWorkerSseToList,
  buildEnrollmentCommand,
  bytesPerSecToMibInput,
  formatGraceRemaining,
  mibToBytesPerSec,
} from '../src/lib/workers'
import { parseWorkerSseMessage, subscribeWorkerEvents } from '../src/lib/workers-sse'

describe('WorkerQuotaExceededError', () => {
  test('decodeAdmin throws typed WorkerQuotaExceededError with current_online_worker on 409 worker_quota_exceeded', async () => {
    const response = new Response(
      JSON.stringify({
        code: 'worker_quota_exceeded',
        error: 'Edition allows up to 1 active online worker',
        params: { current_online_worker: { id: 'wrk_local_01', name: 'local-sidecar' }, max_online_workers: 1 },
      }),
      { status: 409, headers: { 'Content-Type': 'application/json' } },
    )

    let caught: unknown
    try {
      await decodeAdmin(response)
    } catch (error) {
      caught = error
    }

    expect(caught).toBeInstanceOf(WorkerQuotaExceededError)
    expect(isWorkerQuotaExceededError(caught)).toBe(true)
    if (isWorkerQuotaExceededError(caught)) {
      expect(caught.status).toBe(409)
      expect(caught.code).toBe('worker_quota_exceeded')
      expect(caught.currentOnlineWorker).toEqual({ id: 'wrk_local_01', name: 'local-sidecar' })
      expect(caught.maxOnlineWorkers).toBe(1)
    }
  })

  test('decodeAdmin falls back to standard error when worker_quota_exceeded omits current_online_worker', async () => {
    const response = new Response(JSON.stringify({ code: 'worker_quota_exceeded', error: 'Worker quota exceeded' }), {
      status: 409,
      headers: { 'Content-Type': 'application/json' },
    })

    let caught: unknown
    try {
      await decodeAdmin(response)
    } catch (error) {
      caught = error
    }

    expect(caught).toBeInstanceOf(Error)
    expect(isWorkerQuotaExceededError(caught)).toBe(false)
    expect((caught as Error & { code?: string; status?: number }).code).toBe('worker_quota_exceeded')
    expect((caught as Error & { code?: string; status?: number }).status).toBe(409)
  })
})

describe('workers-sse', () => {
  test('encodes worker IDs and supports unfiltered streams', async () => {
    for (const [workerId, expected] of [
      [undefined, '/workers/events'],
      ['wrk_abc/1', '/workers/events?worker_id=wrk_abc%2F1'],
    ] as const) {
      const request = Promise.withResolvers<string>()
      const subscription = subscribeWorkerEvents({
        workerId,
        fetchFn: (path) => {
          request.resolve(path)
          return Promise.resolve(new Response())
        },
      })
      try {
        expect(await request.promise).toBe(expected)
      } finally {
        subscription.close()
      }
    }
  })

  test('parses all 6 worker SSE events and rejects/ignores unknown or malformed frames', () => {
    expect(
      parseWorkerSseMessage({
        event: 'worker_state',
        data: JSON.stringify({
          worker_id: 'wrk_1',
          admin_state: 'active',
          connection_state: 'online',
          timestamp_ms: 1700000000000,
        }),
      }),
    ).toEqual({
      type: 'worker_state',
      payload: { worker_id: 'wrk_1', admin_state: 'active', connection_state: 'online', timestamp_ms: 1700000000000 },
    })

    expect(
      parseWorkerSseMessage({
        event: 'worker_telemetry',
        data: JSON.stringify({
          worker_id: 'wrk_1',
          telemetry: {
            timestamp_ms: 1700000001000,
            available_memory_bytes: 1024,
            runtime_root_available_bytes: 2048,
            gpu_devices: [],
            active_tasks: 2,
            queued_tasks: 0,
            active_downloads: 1,
          },
          capability_slots: [],
          timestamp_ms: 1700000001000,
        }),
      })?.type,
    ).toBe('worker_telemetry')

    expect(
      parseWorkerSseMessage({
        event: 'component_job',
        data: JSON.stringify({
          worker_id: 'wrk_1',
          job_id: 'job_1',
          component_id: 'llama.cpp',
          progress: {
            job_id: 'job_1',
            component_id: 'llama.cpp',
            stage: 'extracting',
            downloaded_bytes: 512,
            total_bytes: 1024,
          },
          timestamp_ms: 1700000002000,
        }),
      })?.type,
    ).toBe('component_job')

    expect(
      parseWorkerSseMessage({
        event: 'model_download',
        data: JSON.stringify({
          worker_id: 'wrk_1',
          job_id: 'dl_1',
          progress: { job_id: 'dl_1', stage: 'downloading', downloaded_bytes: 100, total_bytes: 1000 },
          timestamp_ms: 1700000003000,
        }),
      })?.type,
    ).toBe('model_download')

    expect(
      parseWorkerSseMessage({
        event: 'worker_models_changed',
        data: JSON.stringify({ worker_id: 'wrk_1', models: [], timestamp_ms: 1700000004000 }),
      })?.type,
    ).toBe('worker_models_changed')

    expect(
      parseWorkerSseMessage({
        event: 'worker_tasks_changed',
        data: JSON.stringify({ worker_id: 'wrk_1', active_task_ids: ['t1'], timestamp_ms: 1700000005000 }),
      })?.type,
    ).toBe('worker_tasks_changed')

    expect(parseWorkerSseMessage({ event: 'unknown_event', data: '{"worker_id":"wrk_1"}' })).toBeNull()
    expect(() => parseWorkerSseMessage({ event: 'worker_state', data: '{not-json' })).toThrow()
    expect(() => parseWorkerSseMessage({ event: 'worker_state', data: '{}' })).toThrow()
  })

  test('dispatches a CR-only frame without waiting for another chunk or EOF', async () => {
    const received = Promise.withResolvers<string>()
    const sub = subscribeWorkerEvents({
      fetchFn: () =>
        Promise.resolve(
          new Response(
            new ReadableStream({
              start(controller) {
                controller.enqueue(new TextEncoder().encode('event: worker_state\rdata: {"worker_id":"live"}\r\r'))
              },
            }),
          ),
        ),
      onWorkerState: ({ worker_id }) => received.resolve(worker_id),
    })
    try {
      expect(await received.promise).toBe('live')
    } finally {
      sub.close()
    }
  })
  test('preserves the event name when CRLF spans chunks without replay', async () => {
    const messages: string[] = []
    const end = Promise.withResolvers<void>()
    const encoder = new TextEncoder()
    const sub = subscribeWorkerEvents({
      fetchFn: () =>
        Promise.resolve(
          new Response(
            new ReadableStream({
              start(controller) {
                for (const chunk of [
                  'event: worker_state\r',
                  '\ndata: {"worker_id":"first"}\r',
                  '\n\r',
                  '\nevent: worker_state\ndata: {"worker_id":"last"}\n\n',
                ])
                  controller.enqueue(encoder.encode(chunk))
                controller.close()
              },
            }),
          ),
        ),
      onWorkerState: ({ worker_id }) => messages.push(worker_id),
      onConnectionChange: (connected) => {
        if (!connected) end.resolve()
      },
    })
    try {
      await end.promise
      expect(messages).toEqual(['first', 'last'])
    } finally {
      sub.close()
    }
  })

  test('streams chunked SSE frames, dispatches typed handlers, and stops cleanly on close()', async () => {
    const received: string[] = []
    const connectionStates: boolean[] = []
    let fetchCalls = 0
    const encoder = new TextEncoder()

    const fetchFn = (path: string, init?: RequestInit): Promise<Response> => {
      fetchCalls += 1
      expect(path).toBe('/workers/events?worker_id=wrk_1')
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(
            encoder.encode(
              ': heartbeat\n\n' +
                'event: worker_state\n' +
                'data: {"worker_id":"wrk_1","admin_state":"draining","connection_state":"online","timestamp_ms":100}\n\n',
            ),
          )
          controller.enqueue(
            encoder.encode(
              'event: worker_tasks_changed\n' +
                'data: {"worker_id":"wrk_1","active_task_ids":["task_a","task_b"],"timestamp_ms":200}\n\n',
            ),
          )
          init?.signal?.addEventListener('abort', () => {
            try {
              controller.close()
            } catch {
              // ignore already closed
            }
          })
        },
      })
      return Promise.resolve(new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } }))
    }

    const done = Promise.withResolvers<void>()
    const sub = subscribeWorkerEvents({
      workerId: 'wrk_1',
      fetchFn,
      onWorkerState: (data) => {
        received.push(`state:${data.admin_state}`)
      },
      onWorkerTasksChanged: (data) => {
        received.push(`tasks:${data.active_task_ids.length}`)
        done.resolve()
      },
      onConnectionChange: (connected) => {
        connectionStates.push(connected)
      },
    })

    await done.promise
    sub.close()
    await Promise.resolve()
    await Promise.resolve()

    expect(fetchCalls).toBe(1)
    expect(received).toEqual(['state:draining', 'tasks:2'])
    expect(connectionStates).toEqual([true])
  })

  test('close() never emits onConnectionChange(false) when closed mid-stream or before fetch resolves', async () => {
    const connectionStates: boolean[] = []
    const started = Promise.withResolvers<void>()
    const fetchGate = Promise.withResolvers<Response>()
    let receivedAbortSignal: AbortSignal | null | undefined

    const sub = subscribeWorkerEvents({
      workerId: 'wrk_2',
      fetchFn: (_path, init) => {
        receivedAbortSignal = init?.signal
        started.resolve()
        return fetchGate.promise
      },
      onConnectionChange: (connected) => {
        connectionStates.push(connected)
      },
    })

    await started.promise
    // Close before fetch resolves (simulates rapid workerId switch / unmount)
    sub.close()
    expect(receivedAbortSignal?.aborted).toBe(true)

    // Even if fetch subsequently resolves with an open stream, no connected/disconnected callbacks fire
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.close()
      },
    })
    fetchGate.resolve(new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } }))

    await fetchGate.promise
    await Promise.resolve()
    await Promise.resolve()
    expect(connectionStates).toEqual([])
  })
})

describe('worker helpers', () => {
  test('buildEnrollmentCommand passes token via --token-stdin and never uses a plaintext --token CLI flag', () => {
    const cmd = buildEnrollmentCommand('https://stravia.example.com/', 'swe_secret_token_123')
    expect(cmd).toContain('--token-stdin')
    expect(cmd).toContain("--platform-url 'https://stravia.example.com'")
    expect(cmd).not.toMatch(/--token\s+/)
    expect(cmd).toContain("'swe_secret_token_123'")
  })

  test('converts MiB/s <-> bytes/s and formats grace countdown cleanly', () => {
    expect(mibToBytesPerSec('50')).toBe(50 * 1024 * 1024)
    expect(mibToBytesPerSec('')).toBeNull()
    expect(mibToBytesPerSec('-1')).toBeNull()
    expect(bytesPerSecToMibInput(50 * 1024 * 1024)).toBe('50')
    expect(bytesPerSecToMibInput(null)).toBe('')

    expect(formatGraceRemaining(10_000 + 272_000, 10_000)).toBe('4m 32s')
    expect(formatGraceRemaining(10_000 + 45_000, 10_000)).toBe('45s')
    expect(formatGraceRemaining(10_000, 10_000)).toBe('0s')
  })

  test('applyWorkerSseToList and applyWorkerSseToDetail patch state and telemetry immutably', () => {
    const summary: WorkerSummaryView = {
      id: 'wrk_1',
      name: 'gpu-01',
      notes: '',
      deployment_mode: 'remote',
      admin_state: 'active',
      connection_state: 'online',
      gpu_summary: {
        primary_name: 'RTX 4090',
        gpu_count: 1,
        total_vram_bytes: 24 * 1024 ** 3,
        free_vram_bytes: 20 * 1024 ** 3,
        used_vram_bytes: 4 * 1024 ** 3,
        backend: 'cuda',
      },
      telemetry_summary: {
        used_slots: 1,
        total_slots: 4,
        available_slots: 3,
        active_tasks: 1,
        queued_tasks: 0,
        active_downloads: 0,
        available_capabilities: ['chat'],
      },
      installed_components: [],
      active_task_count: 1,
      active_download_count: 0,
      installed_model_count: 2,
      route_count: 1,
      tags: ['gpu'],
      created_at: 1,
      updated_at: 1,
    }

    const reconnected = applyWorkerSseToList([{ ...summary, connection_state: 'offline', active_download_count: 2 }], {
      type: 'worker_state',
      payload: { worker_id: summary.id, connection_state: 'online', admin_state: 'active', timestamp_ms: 400 },
    })
    expect(reconnected.needsRefetch).toBe(true)
    expect(reconnected.workers[0].telemetry_summary).toBeNull()
    expect(reconnected.workers[0].active_task_count).toBe(0)
    expect(reconnected.workers[0].active_download_count).toBe(0)

    const listPatched = applyWorkerSseToList([summary], {
      type: 'worker_telemetry',
      payload: {
        worker_id: 'wrk_1',
        telemetry: {
          available_memory_bytes: 16 * 1024 ** 3,
          runtime_root_available_bytes: 100 * 1024 ** 3,
          gpu_devices: [
            {
              device_id: '0',
              used_vram_bytes: 12 * 1024 ** 3,
              free_vram_bytes: 12 * 1024 ** 3,
              utilization_percent: 82,
            },
          ],
          active_tasks: 3,
          queued_tasks: 1,
          active_downloads: 2,
        },
        capability_slots: [
          { capability: 'chat', total_slots: 4, used_slots: 3, available_slots: 1, loaded_models: ['qwen3-8b'] },
        ],
        timestamp_ms: 500,
      },
    })
    expect(listPatched.needsRefetch).toBe(false)
    expect(listPatched.workers[0]?.active_task_count).toBe(3)
    expect(listPatched.workers[0]?.active_download_count).toBe(2)
    expect(listPatched.workers[0]?.gpu_summary?.used_vram_bytes).toBe(12 * 1024 ** 3)
    expect(listPatched.workers[0]?.telemetry_summary?.used_slots).toBe(3)

    const detail: WorkerDetailView = {
      id: 'wrk_1',
      name: 'gpu-01',
      deployment_mode: 'remote',
      admin_state: 'active',
      connection_state: 'online',
      notes: '',
      tags: ['gpu'],
      node_policy: {},
      capability_slots: [],
      available_capabilities: [],
      entitlement_summary: { generation: 1, has_official_grant: false, node_policy: {}, effective_capabilities: [] },
      active_task_ids: [],
      active_downloads: [],
      active_component_job_ids: [],
      installed_model_count: 2,
      route_count: 1,
      credentials: [],
      created_at: 1,
      updated_at: 1,
    }
    const detailPatched = applyWorkerSseToDetail(detail, {
      type: 'worker_state',
      payload: { worker_id: 'wrk_1', admin_state: 'draining', connection_state: 'online', timestamp_ms: 600 },
    })
    expect(detailPatched.detail.admin_state).toBe('draining')
    expect(detailPatched.needsRefetch).toBe(false)
  })
})
