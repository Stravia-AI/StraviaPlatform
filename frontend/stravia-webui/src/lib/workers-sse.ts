import { adminSdk } from '#lib/admin-sdk.js'
import { workerEvents } from '#lib/generated/admin/index.js'
import type {
  ComponentJobEventPayload,
  ModelDownloadEventPayload,
  WorkerModelsChangedEventPayload,
  WorkerSseEvent,
  WorkerStateEventPayload,
  WorkerTasksChangedEventPayload,
  WorkerTelemetryEventPayload,
} from '#lib/types/worker.js'

export interface WorkerEventsSubscription {
  close(): void
}

export interface SubscribeWorkerEventsOptions {
  workerId?: string
  onWorkerState?: (event: WorkerStateEventPayload) => void
  onWorkerTelemetry?: (event: WorkerTelemetryEventPayload) => void
  onComponentJob?: (event: ComponentJobEventPayload) => void
  onModelDownload?: (event: ModelDownloadEventPayload) => void
  onWorkerModelsChanged?: (event: WorkerModelsChangedEventPayload) => void
  onWorkerTasksChanged?: (event: WorkerTasksChangedEventPayload) => void
  onEvent?: (event: WorkerSseEvent) => void
  onConnectionChange?: (connected: boolean) => void
  /** Inactivity timeout before reconnecting a silent stream (server keepalive is 15s). */
  heartbeatTimeoutMs?: number
  /** Initial reconnect delay in ms (doubles up to `maxReconnectDelayMs`). */
  initialReconnectDelayMs?: number
  maxReconnectDelayMs?: number
  /** Test seam for injecting a mock fetch transport. */
  fetchFn?: (path: string, init?: RequestInit) => Promise<Response>
}

const WORKER_SSE_EVENT_NAMES: Record<WorkerSseEvent['type'], true> = {
  worker_state: true,
  worker_telemetry: true,
  component_job: true,
  model_download: true,
  worker_models_changed: true,
  worker_tasks_changed: true,
}

const DEFAULT_HEARTBEAT_TIMEOUT_MS = 45_000
const DEFAULT_INITIAL_RECONNECT_MS = 500
const DEFAULT_MAX_RECONNECT_MS = 10_000

type TimeoutHandle = Parameters<typeof clearTimeout>[0]

function isWorkerSseEventName(value: string): value is WorkerSseEvent['type'] {
  return Object.hasOwn(WORKER_SSE_EVENT_NAMES, value)
}

export function parseWorkerSseMessage(message: { event?: string; data: unknown }): WorkerSseEvent | null {
  if (!message.event || !message.data) return null
  if (!isWorkerSseEventName(message.event)) return null
  const parsed: unknown = typeof message.data === 'string' ? JSON.parse(message.data) : message.data
  if (!parsed || typeof parsed !== 'object' || !('worker_id' in parsed) || typeof parsed.worker_id !== 'string') {
    throw new Error(`Invalid worker SSE payload for event ${message.event}`)
  }
  const type = message.event
  // Validated event tag and required `worker_id` discriminator from backend SSE wire schema.
  return { type, payload: parsed } as WorkerSseEvent
}

// CR 本身就是合法的行尾，不等下一块；只有跨块 CRLF 的 LF 需要跳过。
function joinEventLines(body: ReadableStream<Uint8Array>) {
  let skipLF = false
  return body.pipeThrough(
    new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        if (!chunk.length) return
        if (skipLF && chunk[0] === 10) chunk = chunk.subarray(1)
        skipLF = chunk.at(-1) === 13
        if (skipLF) chunk = chunk.subarray(0, -1)
        if (chunk.length) controller.enqueue(chunk)
        if (skipLF) controller.enqueue(Uint8Array.of(10))
      },
    }),
  )
}

export function subscribeWorkerEvents(options: SubscribeWorkerEventsOptions): WorkerEventsSubscription {
  const {
    workerId,
    onWorkerState,
    onWorkerTelemetry,
    onComponentJob,
    onModelDownload,
    onWorkerModelsChanged,
    onWorkerTasksChanged,
    onEvent,
    onConnectionChange,
    heartbeatTimeoutMs = DEFAULT_HEARTBEAT_TIMEOUT_MS,
    initialReconnectDelayMs = DEFAULT_INITIAL_RECONNECT_MS,
    maxReconnectDelayMs = DEFAULT_MAX_RECONNECT_MS,
    fetchFn,
  } = options

  let stopped = false
  let controller: AbortController | undefined
  let reconnectTimer: TimeoutHandle | undefined
  let reconnectResolve: (() => void) | undefined
  let reconnectDelay = initialReconnectDelayMs

  const dispatch = (event: WorkerSseEvent): void => {
    switch (event.type) {
      case 'worker_state':
        onWorkerState?.(event.payload)
        break
      case 'worker_telemetry':
        onWorkerTelemetry?.(event.payload)
        break
      case 'component_job':
        onComponentJob?.(event.payload)
        break
      case 'model_download':
        onModelDownload?.(event.payload)
        break
      case 'worker_models_changed':
        onWorkerModelsChanged?.(event.payload)
        break
      case 'worker_tasks_changed':
        onWorkerTasksChanged?.(event.payload)
        break
    }
    onEvent?.(event)
  }

  const sleep = (ms: number): Promise<void> => {
    const { promise, resolve } = Promise.withResolvers<void>()
    if (stopped) {
      resolve()
      return promise
    }
    reconnectResolve = resolve
    reconnectTimer = setTimeout(() => {
      reconnectTimer = undefined
      reconnectResolve = undefined
      resolve()
    }, ms)
    return promise
  }

  const connect = async (): Promise<void> => {
    const worker_id = workerId?.trim() || undefined

    while (!stopped) {
      const currentController = new AbortController()
      controller = currentController
      let heartbeatTimer: TimeoutHandle | undefined
      let timedOut = false

      const clearHeartbeat = () => {
        if (heartbeatTimer !== undefined) {
          clearTimeout(heartbeatTimer)
          heartbeatTimer = undefined
        }
      }

      const armHeartbeat = () => {
        clearHeartbeat()
        if (heartbeatTimeoutMs <= 0) return
        heartbeatTimer = setTimeout(() => {
          timedOut = true
          currentController.abort()
        }, heartbeatTimeoutMs)
      }

      try {
        const signal = currentController.signal
        const fetchStream = async (input: RequestInfo | URL, init?: RequestInit) => {
          const request = input instanceof Request ? input : new Request(input, init)
          const url = new URL(request.url)
          const response = await (fetchFn
            ? fetchFn(url.pathname + url.search, { headers: request.headers, signal })
            : adminSdk.client.getConfig().fetch!(request))
          if (response.ok && response.body && !stopped && !signal.aborted) {
            onConnectionChange?.(true)
            reconnectDelay = initialReconnectDelayMs
            armHeartbeat()
            return new Response(joinEventLines(response.body), response)
          }
          return response
        }
        const { stream } = await workerEvents({
          ...adminSdk,
          query: { worker_id },
          signal,
          headers: { Accept: 'text/event-stream' },
          fetch: Object.assign(fetchStream, { preconnect: fetch.preconnect }),
          sseMaxRetryAttempts: 1,
          onSseEvent(message) {
            if (stopped || signal.aborted) return
            armHeartbeat()
            const parsed = parseWorkerSseMessage(message)
            if (parsed && (!worker_id || parsed.payload.worker_id === worker_id)) dispatch(parsed)
          },
        })
        // SDK 回调保留事件名和心跳注释；迭代流驱动读取，重连由外层统一管理。
        while (!stopped && !signal.aborted) {
          if ((await stream.next()).done) break
        }
      } catch (error) {
        clearHeartbeat()
        if (stopped) break
        if (!timedOut && error instanceof DOMException && error.name === 'AbortError') break
      } finally {
        clearHeartbeat()
        if (!stopped) {
          onConnectionChange?.(false)
        }
      }

      if (stopped) break
      await sleep(reconnectDelay)
      reconnectDelay = Math.min(reconnectDelay * 2, maxReconnectDelayMs)
    }
  }

  void connect()

  return {
    close() {
      stopped = true
      if (reconnectTimer !== undefined) {
        clearTimeout(reconnectTimer)
        reconnectTimer = undefined
      }
      reconnectResolve?.()
      reconnectResolve = undefined
      controller?.abort()
    },
  }
}
