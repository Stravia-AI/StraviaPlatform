import { setEndpoint } from './time-window'
import { expect, test, type Locator, type Page, type Request, type Route } from '@playwright/test'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { createServer } from 'node:http'

import { observation_no_visible_output, observation_output_delivered_no_text } from '../src/lib/paraglide/messages.js'
import type {
  ClientErrorSummary,
  ConfirmedUsage,
  ForestRoot,
  InteractionDetail,
  InteractionSummary,
  ObservationContent,
  ObservationContentSummary,
  ObservationEvent,
  RunDetail,
  TraceManifest,
} from '../src/lib/types'
import { prepareApp, routePage, settingResponse } from './prepare-app'

// 模拟共享内容库：同一文本复用同一 content_id，/observations/contents 按 id 回读正文。
const contentTexts = new Map<number, string>()
const contentIds = new Map<string, number>()

function contentOf(text: string): ObservationContentSummary {
  if (text === '') return { refs: [], raw_len: 0 }
  let id = contentIds.get(text)
  if (id === undefined) {
    id = contentIds.size + 1
    contentIds.set(text, id)
    contentTexts.set(id, text)
  }
  const raw_len = new TextEncoder().encode(text).length
  return { refs: [{ content_id: id, raw_len }], raw_len }
}

function contentBody(summary: ObservationContentSummary, separator: string): string {
  return summary.refs.map((ref) => contentTexts.get(ref.content_id)!).join(separator)
}

const inputText = (item: InteractionSummary) => contentBody(item.input, '\n')
const outputText = (item: InteractionSummary) => contentBody(item.output, '\n\n')

function contentsPage(
  ids: number[],
  rewrites: ReadonlyMap<string, string> = new Map(),
): { contents: ObservationContent[] } {
  return {
    contents: ids.flatMap((id) => {
      let body = contentTexts.get(id)
      for (const [from, to] of rewrites) body = body?.replaceAll(from, to)
      return body === undefined
        ? []
        : [{ content_id: id, format: 'text' as const, raw_len: new TextEncoder().encode(body).length, body }]
    }),
  }
}

const DAY = 86_400_000
const startedAt = Date.UTC(2026, 8, 6, 8, 0, 0)
const routeIds = {
  atlas: '11111111-1111-4111-8111-111111111111',
  boreal: '22222222-2222-4222-8222-222222222222',
  cinder: '33333333-3333-4333-8333-333333333333',
  delta: '44444444-4444-4444-8444-444444444444',
  ember: '55555555-5555-4555-8555-555555555555',
} as const
const statusLabels: Record<string, string> = {
  completed: 'Completed',
  failed: 'Failed',
  interrupted: 'Interrupted',
  running: 'Running',
  waiting_client: 'Waiting for client',
}

const usage: ConfirmedUsage = {
  input_tokens: 600,
  output_tokens: 86,
  cache_read_tokens: 320,
  cache_write_tokens: null,
  reasoning_tokens: 44,
}

function interaction(
  id: string,
  rootId: string,
  parentId: string | null,
  model: string,
  routeId: string,
  status: string,
  offset: number,
): InteractionSummary {
  return {
    id,
    root_id: rootId,
    parent_interaction_id: parentId,
    generation_root_id: rootId,
    first_route_id: routeId,
    first_model_display_name: model,
    status,
    started_at: startedAt + offset,
    last_active_at: startedAt + offset + 10_000,
    input: contentOf(
      model === 'Boreal'
        ? ''
        : `**${model} user question**\n\nPlease explain the result using \`Markdown\`.\n\n${Array.from({ length: 20 }, (_, index) => `Input context ${index}`).join('\n\n')}\n\nInput preview ending`,
    ),
    output: contentOf(`${model} client-visible answer`),
    failed_request: false,
    client_output_delivered: true,
    usage,
    debug_status: 'none',
    observation_gap: false,
    matched: true,
    last_event_sequence: 10,
    context_events: [],
  }
}

function runFor(item: InteractionSummary): RunDetail {
  const event: ObservationEvent = {
    sequence: item.last_event_sequence,
    occurred_at: item.last_active_at,
    interaction_id: item.id,
    run_id: `run-${item.id}`,
    rejection_id: null,
    kind: item.status === 'running' ? 'model_turn_started' : 'run_finished',
    payload:
      item.status === 'running'
        ? { model_turn_id: `turn-${item.id}` }
        : { status: 'completed', delivery: { delivered: true } },
  }
  return {
    id: `run-${item.id}`,
    parent_run_id: null,
    generation_node_id: null,
    generation_parent_id: null,
    route_id: item.first_route_id,
    model_display_name: item.first_model_display_name,
    ingress_protocol: 'openai-responses',
    status: item.status,
    terminal_reason: item.status === 'running' || item.status === 'waiting_client' ? null : 'completed',
    user_interrupted: false,
    debug_enabled: false,
    client_output_committed: item.status === 'completed',
    started_at: item.started_at,
    finished_at: item.status === 'completed' ? item.last_active_at : null,
    delivery_completed_at: item.status === 'completed' ? item.last_active_at : null,
    usage: item.usage,
    events: [
      {
        ...event,
        sequence: item.last_event_sequence - 1,
        kind: 'client_visible_content',
        payload: {
          text: outputText(item),
          parts: [{ type: 'text', text: outputText(item) }],
          item: 'text:0',
          block_id: 'block:0',
          complete: true,
        },
      },
      event,
    ],
    trace: null,
  }
}

function failedRequest(
  id: string,
  kind: ClientErrorSummary['kind'],
  occurredAt: number,
  overrides: Partial<Omit<ClientErrorSummary, 'error'>> & { error?: Partial<ClientErrorSummary['error']> } = {},
): ClientErrorSummary {
  return {
    id,
    kind,
    type: kind === 'rejection' ? 'rejected' : 'failed',
    request_id: `req-${id}`,
    started_at: occurredAt,
    duration_ms: null,
    api_key_id: null,
    api_key_name: null,
    client: null,
    model: null,
    model_display_name: null,
    services: [],
    interaction_id: null,
    root_id: null,
    run_id: null,
    debug_status: 'none',
    observation_gap: false,
    ...overrides,
    error: { source: null, code: null, upstream_code: null, message: null, status_code: null, ...overrides.error },
  }
}

const logTime = (timestamp: number) =>
  `${new Intl.DateTimeFormat('en-US', { month: 'numeric', day: 'numeric', year: 'numeric' }).format(new Date(timestamp))} ${new Intl.DateTimeFormat('en-US', { hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23' }).format(new Date(timestamp))}`

// Only minute-precise offsets survive the round trip through a datetime-local input.
const localRangeValue = (offset: number) => {
  const date = new Date(startedAt + offset)
  const pad = (value: number) => String(value).padStart(2, '0')
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`
}

interface ObservationFixture {
  emit(event: ObservationEvent, visibleTail?: string): void
  releaseRemainingRoots(): void
  holdNextRead(id: string): () => void
  addInteraction(item: InteractionSummary): void
  addFailure(request: ClientErrorSummary, detail?: { events?: ObservationEvent[]; trace?: TraceManifest | null }): void
  holdNextFailureRead(): () => void
  reset(): void
  updateRun(interactionId: string, patch: Partial<Pick<RunDetail, 'status' | 'terminal_reason'>>): void
  forestRequests: URL[]
  summaryRequests: URL[]
  detailRequests: URL[]
  eventRequests: URL[]
  /** 每次内容请求的 id、客户端带来的验证器、服务端签发的 ETag 与答复状态码。 */
  contentRequests: Array<{ ids: number[]; ifNoneMatch: string | null; etag: string | null; status: number }>
  /** 之后的内容请求答复 500，用于验证读取失败与重试。 */
  failContents(failing: boolean): void
  /** 改写某段正文（模拟凭据映射变化后重新遮蔽）；ETag 随之变化。 */
  rewriteContent(from: string, to: string): void
  failureRequests: URL[]
  failureDetailRequests: URL[]
  debugWrites: Array<{ enabled: boolean; confirmed: boolean }>
  debugDeletes: number[]
}

function distanceFromBottom(viewport: Locator): Promise<number> {
  return viewport.evaluate((element) => element.scrollHeight - element.clientHeight - element.scrollTop)
}

/** Windowed bodies only mount nearby text: walk the viewport top to bottom and tally every `Increment N` paragraph. */
async function collectIncrements(viewport: Locator): Promise<{ seen: number[]; duplicated: number[] }> {
  // 通过 Home 键取消贴底并收敛回顶端，避免直接写 scrollTop 与进行中的 scrollToEnd 竞争。
  await viewport.focus()
  await viewport.press('Home')
  await expect.poll(() => viewport.evaluate((element) => element.scrollTop)).toBeLessThanOrEqual(1)
  return viewport.evaluate(async (element) => {
    const seen = new Set<number>()
    const duplicated = new Set<number>()
    element.scrollTop = 0
    for (;;) {
      // 两帧：先让 IntersectionObserver 回调触发挂载，再让 Svelte 完成渲染。
      const { promise, resolve } = Promise.withResolvers<void>()
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()))
      await promise
      const mounted = new Set<number>()
      for (const node of element.querySelectorAll('p')) {
        const match = /^Increment (\d+)$/.exec(node.textContent ?? '')
        if (!match) continue
        const value = Number(match[1])
        if (mounted.has(value)) duplicated.add(value)
        mounted.add(value)
        seen.add(value)
      }
      if (element.scrollTop + element.clientHeight >= element.scrollHeight - 1) break
      element.scrollTop += element.clientHeight / 2
    }
    return { seen: [...seen].sort((a, b) => a - b), duplicated: [...duplicated] }
  })
}

// 向上滚到加载行出现，并每帧记录锚点相对视口的位置；加载前、加载中与加载后都不允许位移。
async function revealLoaderTrackingAnchor(
  viewport: Locator,
  selector: string,
  text?: string,
  waitForStableAnchor = false,
): Promise<void> {
  // 加载行铺在列表顶端的起始内边距里：先滚到顶端，它才进入视口。
  await viewport.evaluate((element) => {
    element.scrollTop = 0
  })
  await expect
    .poll(() => viewport.evaluate((element) => element.querySelector('[data-older-loader]') !== null))
    .toBe(true)
  // Offscreen bodies are materialized asynchronously. Start measuring once the reader's anchor exists.
  await expect
    .poll(() =>
      viewport.evaluate(
        (element, { selector, text }) =>
          [...element.querySelectorAll(selector)].some(
            (candidate) => text === undefined || candidate.textContent === text,
          ),
        { selector, text },
      ),
    )
    .toBe(true)
  await viewport.evaluate(
    async (element, { selector, text, waitForStableAnchor }) => {
      const offset = () => {
        const anchor = [...element.querySelectorAll(selector)].find(
          (candidate) => text === undefined || candidate.textContent === text,
        )
        return anchor ? anchor.getBoundingClientRect().top - element.getBoundingClientRect().top : Number.NaN
      }
      if (waitForStableAnchor) {
        // 等新挂载的虚拟行完成测量补偿；请求仍被拦住，不丢失释放后的任何帧。
        const { promise, resolve } = Promise.withResolvers<void>()
        let previous = Number.NaN
        let stableFrames = 0
        const check = () => {
          const current = offset()
          stableFrames = Number.isFinite(current) && current === previous ? stableFrames + 1 : 0
          previous = current
          if (stableFrames === 2) resolve()
          else requestAnimationFrame(check)
        }
        requestAnimationFrame(check)
        await promise
      }
      const samples: number[] = []
      const tracker = { samples, frame: 0 }
      const sample = () => {
        samples.push(offset())
        tracker.frame = requestAnimationFrame(sample)
      }
      sample()
      Object.assign(window, { anchorTracker: tracker })
    },
    { selector, text, waitForStableAnchor },
  )
}

async function stopAnchorTracking(page: Page): Promise<number[]> {
  // 再多采两帧，覆盖补入历史后的首次绘制。
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))))
  return page.evaluate(() => {
    const tracker = (window as unknown as { anchorTracker: { samples: number[]; frame: number } }).anchorTracker
    cancelAnimationFrame(tracker.frame)
    return tracker.samples
  })
}

function expectAnchorHeld(samples: number[]): void {
  expect(samples.length).toBeGreaterThan(2)
  const spread = Math.max(...samples) - Math.min(...samples)
  expect(spread).toBeLessThan(1)
}

async function installObservationFixture(
  page: Page,
  holdRemainingRoots = false,
  captureDebug = false,
  emptyRunningOutput = false,
  transformDetail?: (detail: InteractionDetail) => void,
  clockStart = startedAt,
  initialRoots?: ForestRoot[],
): Promise<ObservationFixture> {
  await page.clock.setFixedTime(clockStart + 300_000)
  let releaseRemainingRoots!: () => void
  const remainingRootsReady = new Promise<void>((resolve) => {
    releaseRemainingRoots = resolve
  })
  if (!holdRemainingRoots) releaseRemainingRoots()
  const atlas = interaction('interaction-atlas', 'root-a', null, 'Atlas', routeIds.atlas, 'completed', 0)
  const boreal = interaction(
    'interaction-boreal',
    'root-a',
    atlas.id,
    'Boreal',
    routeIds.boreal,
    'waiting_client',
    60_000,
  )
  const cinder = interaction('interaction-cinder', 'root-a', atlas.id, 'Cinder', routeIds.cinder, 'running', 120_000)
  if (emptyRunningOutput) cinder.output = contentOf('')
  const contextSiblings = ['Context One', 'Context Two', 'Context Three', 'Context Four', 'Context Five'].map(
    (model, index) =>
      interaction(
        `interaction-context-${index + 1}`,
        'root-a',
        atlas.id,
        model,
        routeIds.atlas,
        'completed',
        10_000 + index * 5_000,
      ),
  )
  const delta = interaction('interaction-delta', 'root-b', null, 'Delta', routeIds.delta, 'completed', 180_000)
  const ember = interaction('interaction-ember', 'root-c', null, 'Ember', routeIds.ember, 'completed', 240_000)
  const roots: ForestRoot[] = initialRoots ?? [
    { id: 'root-a', last_active_at: cinder.last_active_at, interactions: [atlas, boreal, cinder, ...contextSiblings] },
    { id: 'root-b', last_active_at: delta.last_active_at, interactions: [delta] },
    { id: 'root-c', last_active_at: ember.last_active_at, interactions: [ember] },
  ]
  if (clockStart !== startedAt) {
    for (const root of roots) {
      root.last_active_at += clockStart - startedAt
      for (const item of root.interactions) {
        item.started_at += clockStart - startedAt
        item.last_active_at += clockStart - startedAt
      }
    }
  }
  const recordedRuns = new Map(roots.flatMap((root) => root.interactions).map((item) => [item.id, runFor(item)]))
  const forestRequests: URL[] = []
  const summaryRequests: URL[] = []
  const detailRequests: URL[] = []
  const eventRequests: URL[] = []
  const contentRequests: ObservationFixture['contentRequests'] = []
  let contentsFailing = false
  // 凭据映射变化后的重新遮蔽：只作用于本夹具，不污染其他用例共享的正文表。
  const contentRewrites = new Map<string, string>()
  const heldDetails = new Map<string, Promise<void>>()
  let resetRequired = false
  const debugWrites: Array<{ enabled: boolean; confirmed: boolean }> = []
  const debugDeletes: number[] = []
  const streamEvents: ObservationEvent[] = []
  let debugEnabled = false
  let snapshotSequence = 10
  const failures: ClientErrorSummary[] = []
  const failureDetails = new Map<string, { events: ObservationEvent[]; trace: TraceManifest | null }>()
  const failureRequests: URL[] = []
  const failureDetailRequests: URL[] = []
  let heldFailureList: Promise<void> | undefined

  const rootFor = (id: string, status?: string | null): ForestRoot => {
    const root = roots.find((candidate) => candidate.interactions.some((item) => item.id === id))!
    return {
      ...root,
      interactions: root.interactions.map((item) => ({ ...item, matched: !status || item.status === status })),
    }
  }

  await page.route('**/api/v1/performance/recording', async (route) => {
    const request = route.request()
    if (request.method() === 'PUT') {
      const body = request.postDataJSON() as { enabled: boolean }
      debugWrites.push({ enabled: body.enabled, confirmed: true })
      debugEnabled = body.enabled
    }
    await route.fulfill({
      json: {
        data: {
          enabled: debugEnabled,
          started_at: debugEnabled ? Date.now() : null,
          expires_at: debugEnabled ? Date.now() + 900_000 : null,
          remaining_ms: debugEnabled ? 900_000 : 0,
          max_duration_secs: 900,
        },
      },
    })
  })

  await page.route('**/api/v1/observations/**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const path = url.pathname.replace('/api/v1', '')

    if (/^\/observations\/interactions\/[^/]+\/live$/.test(path)) {
      await route.fulfill({ contentType: 'text/event-stream', body: 'event: live_snapshot\ndata: {"blocks":[]}\n\n' })
      return
    }

    if (path === '/observations/events') {
      if (resetRequired) {
        resetRequired = false
        streamEvents.length = 0
        await route.fulfill({
          contentType: 'text/event-stream',
          body: `event: reset_required\ndata: ${JSON.stringify({ snapshot_sequence: snapshotSequence })}\n\n`,
        })
        return
      }
      const event = streamEvents.find((item) => item.sequence > Number(url.searchParams.get('after')))
      const known = roots.flatMap((root) => root.interactions).find((item) => item.id === event?.interaction_id)
      const change = event && {
        sequence: event.sequence,
        occurred_at: event.occurred_at,
        interaction_id: event.interaction_id,
        root_id: known?.root_id ?? null,
        run_id: event.run_id,
        rejection_id: event.rejection_id,
        kind: event.kind,
        boundary: event.kind === 'run_finished',
      }
      const body = event ? `id: ${event.sequence}\nevent: observation\ndata: ${JSON.stringify(change)}\n\n` : ''
      await route.fulfill({ contentType: 'text/event-stream', body })
      return
    }

    if (path === '/observations/contents') {
      const ids = (url.searchParams.get('ids') ?? '').split(',').map(Number)
      const ifNoneMatch = request.headers()['if-none-match'] ?? null
      if (contentsFailing) {
        contentRequests.push({ ids, ifNoneMatch, etag: null, status: 500 })
        await route.fulfill({ status: 500, json: { error: 'content store offline', code: 'internal' } })
        return
      }
      const body = contentsPage(ids, contentRewrites)
      const etag = `"${createHash('sha256').update(JSON.stringify(body)).digest('hex')}"`
      const status = ifNoneMatch === etag ? 304 : 200
      contentRequests.push({ ids, ifNoneMatch, etag, status })
      if (status === 304) await route.fulfill({ status, headers: { etag } })
      else await route.fulfill({ headers: { etag }, json: { data: body } })
      return
    }

    if (path === '/observations/debug') {
      await route.fulfill({
        json: {
          data: {
            always_on: true,
            rolling_window_secs: 3600,
            rolling_bytes: 0,
            pinned_bytes: 0,
            retained_bytes: 0,
            pinned_error_count: 0,
            partial_trace_count: 0,
            retention_days: 7,
          },
        },
      })
      return
    }
    if (path === '/observations/platform-errors') {
      await route.fulfill({ json: { data: { items: [], total: 0, next_cursor: null } } })
      return
    }
    if (path === '/observations/upstream-errors') {
      await route.fulfill({
        json: { data: { items: [], total: 0, next_cursor: null, snapshot_sequence: snapshotSequence } },
      })
      return
    }

    if (path === '/observations/client-errors') {
      failureRequests.push(url)
      const heldList = heldFailureList
      heldFailureList = undefined
      if (heldList) await heldList
      const start = Number(url.searchParams.get('start_at'))
      const end = Number(url.searchParams.get('end_at'))
      const limit = Number(url.searchParams.get('limit') ?? 30)
      const cursor = url.searchParams.get('cursor')
      const type = url.searchParams.get('type')
      const sorted = failures
        .filter((item) => item.started_at >= start && item.started_at < end && (!type || item.type === type))
        .toSorted((a, b) => b.started_at - a.started_at || a.kind.localeCompare(b.kind) || a.id.localeCompare(b.id))
      let offset = 0
      if (cursor) {
        const marker = JSON.parse(cursor) as { kind: string; id: string }
        offset = sorted.findIndex((item) => item.kind === marker.kind && item.id === marker.id) + 1
      }
      const items = sorted.slice(offset, offset + limit)
      const last = items.at(-1)
      await route.fulfill({
        json: {
          data: {
            items,
            total: sorted.length,
            next_cursor:
              last && offset + limit < sorted.length
                ? JSON.stringify({ started_at: last.started_at, kind: last.kind, id: last.id })
                : null,
            snapshot_sequence: snapshotSequence,
          },
        },
      })
      return
    }

    const failureDetailMatch = path.match(/^\/observations\/client-errors\/([^/]+)\/([^/]+)$/)
    if (failureDetailMatch) {
      failureDetailRequests.push(url)
      const kind = decodeURIComponent(failureDetailMatch[1])
      const id = decodeURIComponent(failureDetailMatch[2])
      const matched = failures.find((item) => item.kind === kind && item.id === id)
      if (!matched) {
        await route.fulfill({ status: 404, json: { error: 'Failed request not found' } })
        return
      }
      const detail = failureDetails.get(`${kind}:${id}`)
      await route.fulfill({
        json: {
          data: {
            request: matched,
            events: detail?.events ?? [],
            trace: detail?.trace ?? null,
            snapshot_sequence: snapshotSequence,
          },
        },
      })
      return
    }

    if (path === '/observations/interactions/changes') {
      summaryRequests.push(url)
      const query = request.postDataJSON() as {
        filters: { status?: string; start_at: number; end_at: number }
        roots: Array<{
          root_id: string
          known_interactions: Array<{ id: string; last_event_sequence: number; matched: boolean; debug_status: string }>
        }>
      }
      for (const [key, value] of Object.entries(query.filters))
        if (value != null) url.searchParams.set(key, String(value))
      const changes = query.roots.map((baseline) => {
        const found = roots.find((root) => root.id === baseline.root_id)
        if (!found)
          return {
            root_id: baseline.root_id,
            last_active_at: 0,
            interactions: [],
            removed_interaction_ids: baseline.known_interactions.map((item) => item.id),
            removal_reason: 'deleted',
          }
        const root = rootFor(found.interactions[0].id, query.filters.status)
        if (!root.interactions.some((item) => item.matched))
          return {
            root_id: root.id,
            last_active_at: root.last_active_at,
            interactions: [],
            removed_interaction_ids: root.interactions.map((item) => item.id),
            removal_reason: 'filter',
          }
        return {
          root_id: root.id,
          last_active_at: root.last_active_at,
          interactions: root.interactions.filter((item) => {
            const known = baseline.known_interactions.find((entry) => entry.id === item.id)
            return (
              !known ||
              known.last_event_sequence !== item.last_event_sequence ||
              known.matched !== item.matched ||
              known.debug_status !== item.debug_status
            )
          }),
          removed_interaction_ids: [],
          removal_reason: null,
        }
      })
      await route.fulfill({
        json: {
          data: {
            changes,
            root_total: roots.filter(
              (root) => !query.filters.status || root.interactions.some((item) => item.status === query.filters.status),
            ).length,
            reset_required: false,
            snapshot_sequence: snapshotSequence,
          },
        },
      })
      return
    }

    const detailMatch = path.match(/^\/observations\/interactions\/([^/]+)(\/events)?$/)
    if (detailMatch) {
      const eventsOnly = Boolean(detailMatch[2])
      if (eventsOnly) eventRequests.push(url)
      else detailRequests.push(url)
      const id = decodeURIComponent(detailMatch[1])
      const status = url.searchParams.get('status')
      const root = rootFor(id, status)
      const selected = root.interactions.find((item) => item.id === id)!
      const detail: InteractionDetail = {
        interaction: selected,
        input_text: inputText(selected),
        output_text: outputText(selected),
        root,
        runs: [{ ...recordedRuns.get(selected.id)!, debug_enabled: captureDebug }],
        snapshot_sequence: snapshotSequence,
        older_events_cursor: null,
      }
      transformDetail?.(detail)
      snapshotSequence = Math.max(
        snapshotSequence,
        ...detail.runs.flatMap((run) => run.events.map((event) => event.sequence)),
      )
      detail.snapshot_sequence = snapshotSequence
      const through = Number(url.searchParams.get('through_sequence') ?? snapshotSequence)
      const before = url.searchParams.get('before_sequence')
      const after = url.searchParams.get('after_sequence')
      const limit = Number(url.searchParams.get('limit') ?? 200)
      const candidates = detail.runs
        .flatMap((run) => run.events)
        .filter(
          (event) =>
            event.sequence <= through &&
            (before === null || event.sequence < Number(before)) &&
            (after === null || event.sequence > Number(after)),
        )
        .sort((a, b) => a.sequence - b.sequence)
      const chosen = after === null ? candidates.slice(-limit) : candidates.slice(0, limit)
      const sequences = new Set(chosen.map((event) => event.sequence))
      const cursor =
        candidates.length > chosen.length ? (after === null ? chosen[0].sequence : chosen.at(-1)!.sequence) : null
      detail.runs = detail.runs.map((run) => ({
        ...run,
        events: run.events.filter((event) => sequences.has(event.sequence)),
      }))
      detail.older_events_cursor = cursor
      const data = eventsOnly ? { runs: detail.runs, snapshot_sequence: through, next_cursor: cursor } : detail
      const body = JSON.stringify({ data })
      const held = heldDetails.get(id)
      heldDetails.delete(id)
      if (held) await held
      await route.fulfill({ contentType: 'application/json', body })
      return
    }

    if (path === '/observations/interactions') {
      forestRequests.push(url)
      const start = Number(url.searchParams.get('start_at'))
      const end = Number(url.searchParams.get('end_at'))
      const status = url.searchParams.get('status')
      const cursor = url.searchParams.get('cursor')
      if (cursor) await remainingRootsReady
      const matchingRoots = roots.filter((root) => {
        const latest = Math.max(...root.interactions.map((item) => item.last_active_at))
        return latest >= start && latest < end && (!status || root.interactions.some((item) => item.status === status))
      })
      const pageRoots = (cursor === 'remaining-roots' ? matchingRoots.slice(1) : matchingRoots.slice(0, 1)).map(
        (root) => rootFor(root.interactions[0].id, status),
      )
      await route.fulfill({
        json: {
          data: {
            anchor_at: end,
            window_index: 0,
            window_start: start,
            window_end: end,
            roots: pageRoots,
            root_total: matchingRoots.length,
            next_cursor: matchingRoots.length > 1 && !cursor ? 'remaining-roots' : null,
            snapshot_sequence: snapshotSequence,
          },
        },
      })
      return
    }

    await route.fallback()
  })

  return {
    releaseRemainingRoots,
    holdNextRead(id) {
      let release!: () => void
      heldDetails.set(
        id,
        new Promise<void>((resolve) => {
          release = resolve
        }),
      )
      return release
    },
    addInteraction(item) {
      const root = roots.find((candidate) => candidate.id === item.root_id)
      if (root) {
        root.interactions.push(item)
        root.last_active_at = Math.max(root.last_active_at, item.last_active_at)
      } else roots.push({ id: item.root_id, last_active_at: item.last_active_at, interactions: [item] })
      recordedRuns.set(item.id, runFor(item))
    },
    addFailure(request, detail) {
      failures.push(request)
      failureDetails.set(`${request.kind}:${request.id}`, {
        events: detail?.events ?? [],
        trace: detail?.trace ?? null,
      })
    },
    holdNextFailureRead() {
      let release!: () => void
      heldFailureList = new Promise<void>((resolve) => {
        release = resolve
      })
      return release
    },
    reset() {
      resetRequired = true
    },
    // run_state_changed 不再带载荷：Run 的状态与终止原因是 Run 列，由夹具直接改写。
    updateRun(interactionId, patch) {
      const run = recordedRuns.get(interactionId)!
      Object.assign(run, patch)
      const known = roots.flatMap((root) => root.interactions).find((item) => item.id === interactionId)!
      if (patch.status) known.status = patch.status
    },
    emit(event, visibleTail) {
      snapshotSequence = Math.max(snapshotSequence, event.sequence)
      const known = roots.flatMap((root) => root.interactions).find((item) => item.id === event.interaction_id)
      if (known) {
        known.last_event_sequence = event.sequence
        known.last_active_at = event.occurred_at
        const root = roots.find((item) => item.id === known.root_id)!
        root.last_active_at = Math.max(...root.interactions.map((item) => item.last_active_at))
        const run = recordedRuns.get(known.id)!
        run.events.push(event)
        if (event.kind === 'client_visible_content') {
          const payload = event.payload as { text: string; item: string; block_id: string }
          payload.item = payload.item === 'text:0' ? `text:${event.sequence}` : payload.item
          payload.block_id = payload.block_id === 'block:0' ? `block:${event.sequence}` : payload.block_id
          known.output = contentOf(outputText(known) + payload.text)
        } else {
          known.output = contentOf(visibleTail ?? `Updated at sequence ${event.sequence}`)
        }
        if (event.kind === 'run_finished') {
          const payload = event.payload as { status?: string }
          known.status = payload.status ?? 'completed'
          run.status = payload.status ?? 'completed'
          run.finished_at = event.occurred_at
        } else if (event.kind === 'run_started') {
          known.status = 'running'
          run.status = 'running'
          run.finished_at = null
        }
      }
      streamEvents.push(event)
    },
    forestRequests,
    summaryRequests,
    detailRequests,
    eventRequests,
    contentRequests,
    failContents: (failing) => {
      contentsFailing = failing
    },
    rewriteContent: (from, to) => {
      contentRewrites.set(from, to)
    },
    failureRequests,
    failureDetailRequests,
    debugWrites,
    debugDeletes,
  }
}

async function holdNextContents(page: Page, contentId?: number) {
  const pending = Promise.withResolvers<Request>()
  const release = Promise.withResolvers<void>()
  const pattern = '**/api/v1/observations/contents?**'
  const intercept = async (route: Route) => {
    const request = route.request()
    const ids = new URL(request.url()).searchParams.get('ids')!.split(',').map(Number)
    if (contentId !== undefined && !ids.includes(contentId)) return route.fallback()
    await page.unroute(pattern, intercept)
    const data = contentsPage(ids)
    pending.resolve(request)
    await release.promise
    await route.fulfill({ json: { data } })
  }
  await page.route(pattern, intercept)
  return { pending: pending.promise, release: release.resolve }
}

async function installPersistentObservationStream(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const browser: Window = window
    const original = browser.fetch.bind(browser)
    const liveScopes: string[] = []
    const eventScopes: string[] = []
    Object.assign(window, { observationLiveScopes: liveScopes, observationEventScopes: eventScopes })
    browser.fetch = async (input, init) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
      const globalScope = url.includes('/observations/events?')
      const liveScope = /\/observations\/interactions\/[^/]+\/live(?:\?|$)/.test(url)
      if (!globalScope && !liveScope) return original(input, init)
      if (liveScope) liveScopes.push(url)
      if (globalScope) eventScopes.push(url)
      let remove = () => {}
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          const encoder = new TextEncoder()
          const receive = (event: Event) => {
            if (!(event instanceof CustomEvent)) return
            if (event.detail === 'disconnect') {
              remove()
              controller.close()
            } else {
              const message = String(event.detail)
              const live = /event: live_/.test(message)
              const selected = /\/interactions\/([^/]+)\/live/.exec(url)?.[1]
              const dataLine = message.split('\n').find((line) => line.startsWith('data: '))
              const data = dataLine ? (JSON.parse(dataLine.slice(6)) as { interaction_id?: string }) : {}
              if (live === liveScope && (!live || !data.interaction_id || data.interaction_id === selected)) {
                controller.enqueue(encoder.encode(message))
              }
            }
          }
          remove = () => window.removeEventListener('observation-fixture', receive)
          window.addEventListener('observation-fixture', receive)
          init?.signal?.addEventListener(
            'abort',
            () => {
              remove()
              controller.close()
            },
            { once: true },
          )
          if (liveScope) controller.enqueue(encoder.encode('event: live_snapshot\ndata: {"blocks":[]}\n\n'))
        },
        cancel() {
          remove()
        },
      })
      return new Response(body, { headers: { 'Content-Type': 'text/event-stream' } })
    }
  })
}

async function sendObservation(page: Page, name: string, data: unknown, sequence?: number): Promise<void> {
  if (name === 'observation') {
    const event = data as ObservationEvent
    data = {
      sequence: event.sequence,
      occurred_at: event.occurred_at,
      interaction_id: event.interaction_id,
      run_id: event.run_id,
      rejection_id: event.rejection_id,
      root_id: 'root-a',
      kind: event.kind,
      boundary: event.kind === 'run_finished',
    }
  }
  const message = `${sequence === undefined ? '' : `id: ${sequence}\n`}event: ${name}\ndata: ${JSON.stringify(data)}\n\n`
  await page.evaluate((detail) => window.dispatchEvent(new CustomEvent('observation-fixture', { detail })), message)
}

function node(page: Page, name: string, status: string): Locator {
  return page.getByRole('button', { name: `${name}, ${statusLabels[status] ?? status}`, exact: true })
}

async function scrollListToBottom(target: Locator): Promise<void> {
  await target.evaluate((element) => {
    let candidate: HTMLElement | null = element.parentElement
    while (candidate) {
      const overflowY = getComputedStyle(candidate).overflowY
      if ((overflowY === 'auto' || overflowY === 'scroll') && candidate.scrollHeight > candidate.clientHeight) {
        candidate.scrollTop = candidate.scrollHeight
        return
      }
      candidate = candidate.parentElement
    }
  })
}

async function viewportTransform(page: Page): Promise<{ x: number; y: number; zoom: number }> {
  return page.locator('.svelte-flow__viewport').evaluate((element) => {
    const matrix = new DOMMatrixReadOnly(getComputedStyle(element).transform)
    return { x: matrix.e, y: matrix.f, zoom: matrix.a }
  })
}

function longCanvas() {
  const id = 'MapleRidgeClearRiverStonePathOpen'
  const interactions = Array.from({ length: 30 }, (_, i) => {
    const n = i + 1
    const item = interaction(
      `turn-${n}`,
      id,
      i ? `turn-${i}` : null,
      `Code ${n}`,
      routeIds.cinder,
      n === 30 ? 'running' : 'completed',
      n * 9000,
    )
    item.tool_call_count = n % 3
    item.failed_request = n === 19
    return item
  })
  for (const parent of [12, 23])
    for (const model of ['Atlas', 'Ember', 'Delta']) {
      const item = interaction(
        `side-${parent}-${model}`,
        id,
        `turn-${parent}`,
        model,
        routeIds.atlas,
        'completed',
        (parent + 1) * 9000,
      )
      interactions.push(item)
    }
  return { id, interactions, last_active_at: interactions[29].last_active_at }
}

test.describe('Interaction Observation canvas', () => {
  test.beforeEach(async ({ page }) => {
    await prepareApp(page)
  })

  const dir = process.env.LOGS_SCREENSHOTS
  for (const mobile of [false, true]) {
    test.describe(mobile ? 'Touch' : 'Desktop', () => {
      test.use({
        viewport: mobile ? { width: 390, height: 844 } : { width: 1440, height: 900 },
        hasTouch: mobile,
        isMobile: mobile,
        deviceScaleFactor: 1,
        locale: 'zh-CN',
        timezoneId: 'Asia/Shanghai',
        colorScheme: 'dark',
        reducedMotion: 'reduce',
      })
      test('Cinder keeps the time range and canvas position on return', async ({ page }) => {
        await page.addInitScript((collapsed) => {
          localStorage.setItem('stravia-locale', 'zh-CN')
          localStorage.setItem('stravia-sidebar-state', collapsed ? 'collapsed' : 'expanded')
          localStorage.setItem('stravia-experimental-features', 'true')
        }, mobile)
        await installPersistentObservationStream(page)
        await page.route('**/api/v1/workers', (route) => route.fulfill({ json: { data: routePage([]) } }))
        await installObservationFixture(page, false, false, false, undefined, Date.parse('2026-12-14T23:58:00+08:00'))
        await page.goto('/logs')
        const cinder = node(page, 'Cinder', '运行中')
        await expect(cinder).toContainText('Cinder client-visible answer')
        const range = page.getByRole('button', { name: '选择日期和时间范围' })
        await expect(range).toHaveAccessibleName(/2026-12-14 23:53:00 → 实时$/)
        await page.evaluate(() => document.fonts.ready)
        const before = await cinder.boundingBox()
        if (dir) await page.screenshot({ path: dir + (mobile ? '/mobile-logs.png' : '/desktop-logs.png') })
        const title = cinder.getByRole('heading', { name: 'Cinder' })
        if (mobile) await title.tap()
        else await title.click()
        const panel = page.getByRole(mobile ? 'dialog' : 'complementary', { name: '观测详情' })
        await expect(panel.getByRole('heading', { name: 'Cinder' })).toBeVisible()
        await expect(panel.getByText('Cinder client-visible answer')).toBeInViewport()
        if (!mobile) {
          await expect(node(page, 'Context One', '已完成')).toBeInViewport()
          const selected = await cinder.boundingBox()
          expect(selected!.x + selected!.width).toBeLessThanOrEqual((await panel.boundingBox())!.x)
          if (dir) await page.screenshot({ path: dir + '/state-logs-inspector.png' })
        }
        await panel.getByRole('button', { name: '关闭', exact: true }).click()
        await expect(panel).toBeHidden()
        await expect(cinder).toBeFocused()
        await expect(range).toHaveAccessibleName(/2026-12-14 23:53:00 → 实时$/)
        // XYFlow can paint the restored viewport after focus has already returned.
        await expect.poll(() => cinder.boundingBox()).toEqual(before)
        expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(mobile ? 390 : 1440)
      })
    })
  }

  test('keeps project controls together and the focused chain readable on a short phone screen', async ({ page }) => {
    await page.setViewportSize({ width: 385, height: 658 })
    await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' })
    await page.addInitScript(() => {
      localStorage.setItem('stravia-locale', 'zh-CN')
      localStorage.setItem('stravia-background', 'winter')
    })
    await installPersistentObservationStream(page)
    await installObservationFixture(page)
    await page.goto('/projects/default/logs')
    const cinder = node(page, 'Cinder', '运行中')
    await expect(cinder).toContainText('Cinder client-visible answer')
    await page.evaluate(() => document.fonts.ready)
    const main = page.getByRole('main')
    const tabs = main.getByRole('tab')
    await expect(tabs).toHaveCount(3)
    const heading = (await main.getByRole('heading', { level: 1 }).boundingBox())!
    const filter = (await main.getByRole('button', { name: '筛选' }).boundingBox())!
    expect(filter.y).toBeLessThan(heading.y + heading.height)
    expect(await tabs.evaluateAll((items) => new Set(items.map((tab) => tab.getBoundingClientRect().top)).size)).toBe(1)
    const card = (await cinder.boundingBox())!
    const progress = (await main.getByText('2 条活跃链路').boundingBox())!
    const zoom = (await main.locator('.canvas-controls').boundingBox())!
    expect(progress.y + progress.height).toBeLessThanOrEqual(card.y)
    expect(card.y + card.height).toBeLessThanOrEqual(zoom.y)
    if (dir) await page.screenshot({ path: dir + '/mobile-project-logs.png' })

    await page.setViewportSize({ width: 320, height: 658 })
    const preset = (await main
      .getByRole('group', { name: '时间范围', exact: true })
      .locator('button[aria-expanded]')
      .boundingBox())!
    const expand = (await main.getByRole('button', { name: '进入全屏' }).boundingBox())!
    expect(expand.y).toBeLessThan(preset.y + preset.height)
    await main.getByRole('button', { name: '较早' }).click()
    await expect(main.getByText('固定历史', { exact: true })).toBeVisible()
    await expect(main.getByRole('button', { name: '选择日期和时间范围' })).toBeInViewport({ ratio: 1 })
    await main.getByRole('tab', { name: '上游错误' }).click()
    await expect(main.getByRole('tab', { name: '上游错误' })).toHaveAttribute('aria-selected', 'true')
    expect(await main.evaluate((el) => el.scrollWidth - el.clientWidth)).toBe(0)
  })

  test('keeps the canvas surface aligned with app theme, tab focus unclipped, and tail previews on the line grid', async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' })
    await page.addInitScript(() => {
      localStorage.setItem('stravia-theme', sessionStorage.getItem('e2e-theme') ?? 'light')
      localStorage.setItem('stravia-background', 'none')
    })
    const fixture = await installObservationFixture(page)
    fixture.rewriteContent(
      'Cinder client-visible answer',
      'First paragraph that wraps cleanly across two lines in the card preview.\n\nSecond paragraph line.\n\nFinal summary line.',
    )
    await page.goto('/logs')
    const cinder = node(page, 'Cinder', 'running')
    await expect(cinder).toContainText('Final summary line.')

    const lightStyles = await page.evaluate(() => {
      const workspace = getComputedStyle(document.querySelector('.observation-workspace')!)
      const flow = getComputedStyle(document.querySelector('.svelte-flow')!)
      const grid = getComputedStyle(document.querySelector('.canvas-dot-grid')!)
      return {
        workspaceBg: workspace.backgroundColor,
        flowBg: flow.backgroundColor,
        flowColorScheme: flow.colorScheme,
        gridImage: grid.backgroundImage,
      }
    })
    expect(lightStyles.workspaceBg).toBe('oklch(0.974 0.004 240)')
    expect(lightStyles.flowBg).toBe('rgba(0, 0, 0, 0)')
    expect(lightStyles.flowColorScheme).toBe('light')
    expect(lightStyles.gridImage).toContain('radial-gradient(')

    // Multi-paragraph tail preview aligns blocks to the 1rem line grid without vertically slicing the top line.
    const clippedParagraphs = await cinder.locator('.tail-preview').evaluate((viewport) => {
      const vp = viewport.getBoundingClientRect()
      const lineHeight = parseFloat(getComputedStyle(viewport).lineHeight)
      return [...viewport.querySelectorAll('p')].filter((paragraph) => {
        const rect = paragraph.getBoundingClientRect()
        if (rect.bottom <= vp.top + 0.5 || rect.top >= vp.bottom - 0.5) return false
        const offsetFromTop = rect.top - vp.top
        const remainder = ((offsetFromTop % lineHeight) + lineHeight) % lineHeight
        return remainder > 0.5 && lineHeight - remainder > 0.5
      }).length
    })
    expect(clippedParagraphs).toBe(0)

    // Keyboard focus on underline route tabs must not render an outer box-shadow clipped by overflow-x: auto.
    await page.getByRole('button', { name: 'More actions' }).focus()
    await page.keyboard.press('Tab')
    const activeTab = page.getByRole('tab', { selected: true })
    await expect(activeTab).toBeFocused()
    const tabs = page.getByRole('tab')
    expect(await tabs.evaluateAll((items) => new Set(items.map((tab) => tab.getBoundingClientRect().top)).size)).toBe(1)
    expect(await activeTab.evaluate((el) => getComputedStyle(el, '::after').bottom)).toBe('0px')
    expect(await activeTab.evaluate((el) => getComputedStyle(el).boxShadow)).toBe('none')

    // Dark app theme keeps the canvas transparent so the active palette paper shows through instead of #141414.
    await page.evaluate(() => {
      sessionStorage.setItem('e2e-theme', 'dark')
      localStorage.setItem('stravia-theme', 'dark')
    })
    await page.reload()
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    const darkStyles = await page.evaluate(() => {
      const workspace = getComputedStyle(document.querySelector('.observation-workspace')!)
      const flow = getComputedStyle(document.querySelector('.svelte-flow')!)
      return { workspaceBg: workspace.backgroundColor, flowBg: flow.backgroundColor, flowColorScheme: flow.colorScheme }
    })
    expect(darkStyles.workspaceBg).toBe('oklch(0.18 0.008 240)')
    expect(darkStyles.flowBg).toBe('rgba(0, 0, 0, 0)')
    expect(darkStyles.flowColorScheme).toBe('dark')
  })

  test('locating a chain opens its inspector and leaves adjacent nodes available', async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await installObservationFixture(page)
    await page.goto('/logs')
    const jump = page.getByRole('combobox', { name: 'Locate interaction' })
    await jump.click()
    await page.getByRole('option', { name: /Cinder.*Running/ }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText('Cinder client-visible answer')
    // The conversation can render before the canvas reframes for the narrower pane.
    const selected = node(page, 'Cinder', 'running')
    const panel = (await inspector.boundingBox())!
    await expect
      .poll(() => selected.evaluate((element) => element.getBoundingClientRect().right))
      .toBeLessThanOrEqual(panel.x)
    const sibling = node(page, 'Context One', 'completed')
    await expect(sibling).toBeInViewport()
    const box = (await sibling.boundingBox())!
    await sibling.click({ position: { x: box.width - 16, y: box.height / 2 } })
    await expect(sibling.getByRole('heading', { name: 'Context One' })).toBeInViewport()
    await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText(
      'Context One client-visible answer',
    )
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(sibling).toBeFocused()
    await page.getByRole('button', { name: 'Older', exact: true }).click()
    await expect(page.getByText('Fixed range', { exact: true })).toBeVisible()
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    await expect(jump).toBeHidden()
    await expect(page.getByText('Fixed range', { exact: true })).toBeVisible()
  })

  test('returning to a running interaction restores readable cards after fitting a wide forest', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    for (let index = 0; index < 40; index++) {
      fixture.addInteraction(
        interaction(
          `wide-${index}`,
          'root-a',
          'interaction-atlas',
          `Wide ${index}`,
          routeIds.atlas,
          'completed',
          20_000 + index,
        ),
      )
    }
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs')
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    await expect.poll(async () => (await viewportTransform(page)).zoom).toBeLessThan(0.5)
    await page.getByRole('button', { name: 'Back to latest', exact: true }).click()
    await expect.poll(async () => (await viewportTransform(page)).zoom).toBeGreaterThanOrEqual(0.9)
    await expect(node(page, 'Cinder', 'running')).toBeInViewport()
  })

  test('fitting a sparse forest keeps the running card in view', async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    // 一条宽链占据顶部，另一条深链在侧边向下延伸；整图中心没有卡片。
    for (let i = 0; i < 22; i++) {
      fixture.addInteraction(
        interaction(`wide-${i}`, 'root-a', 'interaction-atlas', `Wide ${i}`, routeIds.atlas, 'completed', 200_000 + i),
      )
    }
    for (let i = 0; i < 16; i++) {
      const parent = i ? `deep-${i - 1}` : 'interaction-delta'
      fixture.addInteraction(
        interaction(`deep-${i}`, 'root-b', parent, `Deep ${i}`, routeIds.delta, 'completed', 185_000 + i),
      )
    }
    await page.goto('/logs')
    await page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]').click()
    await page.locator('[data-date-time-range-picker]').getByRole('button', { name: '24 hours', exact: true }).click()
    await expect(page.getByText('2 active', { exact: true })).toBeVisible()
    await expect(node(page, 'Cinder', 'running')).toBeInViewport()
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    await expect.poll(async () => (await viewportTransform(page)).zoom).toBeLessThan(0.5)
    await expect(node(page, 'Cinder', 'running')).toBeInViewport({ ratio: 0.99999 })
  })

  test('a large chain mounts only its viewport instead of measuring every card at the origin', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    for (let index = 0; index < 300; index++) {
      fixture.addInteraction(
        interaction(
          `large-${index}`,
          'root-a',
          index ? `large-${index - 1}` : 'interaction-cinder',
          `Large ${index}`,
          routeIds.cinder,
          index === 299 ? 'running' : 'completed',
          150_000 + index,
        ),
      )
    }
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.addInitScript(() => {
      const probe = { peak: 0 }
      Object.assign(window, { canvasMountProbe: probe })
      new MutationObserver(() => {
        probe.peak = Math.max(probe.peak, document.querySelectorAll('.svelte-flow__node').length)
      }).observe(document, { childList: true, subtree: true })
    })
    await page.goto('/logs')
    await expect(node(page, 'Large 299', 'running')).toBeVisible()
    await expect(page.getByRole('link', { name: 'Svelte Flow' })).toHaveCount(0)
    const peak = await page.evaluate(
      () => (window as unknown as { canvasMountProbe: { peak: number } }).canvasMountProbe.peak,
    )
    expect(peak).toBeLessThan(80)
    await node(page, 'Large 299', 'running').click()
    await expect(
      page
        .getByRole('complementary', { name: 'Observation details' })
        .getByRole('heading', { name: 'Large 299', exact: true, level: 2 }),
    ).toBeVisible()
    await page.getByRole('button', { name: 'Close', exact: true }).click()
    for (let index = 300; index < 600; index++) {
      fixture.addInteraction(
        interaction(
          `large-${index}`,
          'root-a',
          `large-${index - 1}`,
          `Large ${index}`,
          routeIds.cinder,
          index === 599 ? 'running' : 'completed',
          150_000 + index,
        ),
      )
    }
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'large-599',
      run_id: 'run-large-599',
      rejection_id: null,
      kind: 'model_turn_started',
      payload: {},
    })
    await expect.poll(() => fixture.summaryRequests.length > 0).toBe(true)
    await page.getByRole('button', { name: 'Back to latest', exact: true }).click()
    await expect(node(page, 'Large 599', 'running')).toBeVisible()
    await expect(node(page, 'Large 299', 'running')).toHaveCount(0)
    expect(
      await page.evaluate(() => (window as unknown as { canvasMountProbe: { peak: number } }).canvasMountProbe.peak),
    ).toBeLessThan(80)
  })

  test('live revisions render before saving, commit once, and clear on snapshot or disconnect', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await installPersistentObservationStream(page)
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    const conversation = inspector.getByRole('log', { name: 'Conversation' })
    await expect(conversation).toContainText('Cinder client-visible answer')
    const block = {
      block_id: 'live-table',
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      kind: 'client_visible_content_delta' as const,
      model_turn_id: 'turn',
      attempt_id: 'attempt',
      occurred_at: startedAt + 299_000,
      revision: 1,
      text: '\n\n| A | B |\n',
    }
    await sendObservation(page, 'live_content', block)
    const completed = { ...block, revision: 2, text: `${block.text}|---|---|\n| live-cell | other |` }
    await sendObservation(page, 'live_content', completed)
    await expect(conversation.getByRole('cell', { name: 'live-cell', exact: true })).toBeVisible()
    const renderedTable = await conversation.getByRole('table').elementHandle()
    await sendObservation(page, 'live_content', block)
    await expect(conversation.getByRole('cell', { name: 'live-cell', exact: true })).toHaveCount(1)
    expect(await renderedTable.evaluate((element) => element.isConnected)).toBe(true)
    expect(fixture.detailRequests).toHaveLength(1)
    const durable: ObservationEvent = {
      sequence: 11,
      occurred_at: block.occurred_at,
      interaction_id: block.interaction_id,
      run_id: block.run_id,
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: completed.text,
        parts: [{ type: 'text', text: completed.text }],
        block_id: block.block_id,
        item: 'text:live-table',
        model_turn_id: block.model_turn_id,
        attempt_id: block.attempt_id,
        complete: true,
      },
    }
    fixture.emit(durable)
    await sendObservation(page, 'observation', durable, durable.sequence)
    await expect.poll(() => fixture.eventRequests.length).toBe(1)
    await expect(conversation.getByRole('cell', { name: 'live-cell', exact: true })).toHaveCount(1)
    expect(fixture.detailRequests).toHaveLength(1)
    await sendObservation(page, 'live_content', { ...block, block_id: 'transient', text: '\n\ntransient-unsaved' })
    await expect(conversation).toContainText('transient-unsaved')
    await sendObservation(page, 'live_snapshot', { blocks: [] })
    await expect(conversation).not.toContainText('transient-unsaved')
    await sendObservation(page, 'live_content', { ...block, block_id: 'failed', text: '\n\nfailed-unsaved' })
    await sendObservation(page, 'live_gap', {
      interaction_id: block.interaction_id,
      run_id: block.run_id,
      reason: 'live_capacity',
    })
    await expect(inspector.getByRole('alert')).toContainText('Live preview is incomplete')
    await expect(inspector).not.toContainText('could not be saved')
    await sendObservation(page, 'live_gap', {
      interaction_id: block.interaction_id,
      run_id: block.run_id,
      reason: 'persistence_failed',
    })
    await expect(inspector.getByRole('alert').filter({ hasText: 'could not be saved' })).toBeVisible()
    await page.evaluate(() => window.dispatchEvent(new CustomEvent('observation-fixture', { detail: 'disconnect' })))
    await expect(conversation).not.toContainText('failed-unsaved')
    await expect(conversation.getByRole('cell', { name: 'live-cell', exact: true })).toHaveCount(1)
  })

  test('incremental pages keep one upper bound and retry a failed read without dropping or duplicating text', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    await expect(conversation).toContainText('Cinder client-visible answer')
    let failures = 0
    await page.route('**/observations/interactions/interaction-cinder/events?**', async (route) => {
      if (failures++ === 0) await route.fulfill({ status: 503, json: { error: { message: 'Temporary read failure' } } })
      else await route.fallback()
    })
    for (let index = 1; index <= 450; index++)
      fixture.emit({
        sequence: index + 10,
        occurred_at: startedAt + 299_000,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'client_visible_content',
        payload: {
          text: `\n\nIncrement ${index}`,
          parts: [{ type: 'text', text: `\n\nIncrement ${index}` }],
          item: 'text:0',
          block_id: 'block:0',
          complete: true,
        },
      })
    await expect(conversation.getByText('Increment 450', { exact: true })).toHaveCount(1)
    const increments = await collectIncrements(conversation)
    expect(increments.duplicated).toEqual([])
    expect(increments.seen).toEqual(Array.from({ length: 450 }, (_, index) => index + 1))
    const pages = fixture.eventRequests
    expect(pages.map((url) => url.searchParams.get('after_sequence'))).toEqual(['10', '210', '410'])
    expect(pages.map((url) => url.searchParams.get('through_sequence'))).toEqual([null, '460', '460'])
    expect(fixture.detailRequests).toHaveLength(1)
  })

  test('long conversation bodies stay windowed and reachable from both ends', async ({ page }) => {
    const paragraphs = Array.from({ length: 1000 }, (_, index) =>
      `Readable paragraph ${index + 1}: 中文 e\u0301 👩🏽‍💻 ${'body content '.repeat(8)}`.trimEnd(),
    )
    await installPersistentObservationStream(page)
    const fixture = await installObservationFixture(page, false, false, false, (detail) => {
      if (detail.interaction.id !== 'interaction-cinder') return
      detail.interaction.input = contentOf('Short question')
      detail.input_text = 'Short question'
      const visible = detail.runs[0].events.find((event) => event.kind === 'client_visible_content')
      if (!visible) throw new Error('missing visible-content fixture')
      visible.payload = { text: paragraphs.join('\n\n'), block_id: 'long-readable-body', complete: true }
    })
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    await expect(page.getByRole('checkbox')).toHaveCount(0)
    await expect(conversation.getByText(paragraphs[999], { exact: true })).toBeInViewport()
    await expect(conversation.getByText(paragraphs[0], { exact: true })).toHaveCount(0)
    await expect.poll(() => distanceFromBottom(conversation)).toBeLessThanOrEqual(2)
    await conversation.focus()
    await conversation.press('Control+Home')
    await expect(conversation.getByText(paragraphs[0], { exact: true })).toBeInViewport()
    await expect(conversation.getByText(paragraphs[999], { exact: true })).toHaveCount(0)
    const activity = page.getByRole('button', { name: 'New activity · Back to latest', exact: true })
    await expect(activity).toHaveCount(0)
    for (const width of [390, 1280]) {
      await page.setViewportSize({ width, height: 800 })
      const inspector = page.getByRole(width === 390 ? 'dialog' : 'complementary', { name: 'Observation details' })
      await expect(inspector.getByText(paragraphs[0], { exact: true })).toBeInViewport()
      await expect(activity).toHaveCount(0)
    }
    expect(fixture.detailRequests).toHaveLength(1)
    expect(
      await page.evaluate(() => {
        const requests = window as unknown as { observationLiveScopes: string[]; observationEventScopes: string[] }
        return [requests.observationEventScopes.length, requests.observationLiveScopes.length]
      }),
    ).toEqual([1, 1])
    await expect(page.getByRole('button', { name: 'New activity · Back to latest', exact: true })).toHaveCount(0)
    await conversation.press('Control+End')
    await expect(conversation.getByText(paragraphs[999], { exact: true })).toBeInViewport()
    await expect(conversation.getByText(paragraphs[0], { exact: true })).toHaveCount(0)
  })

  test('conversation opens at the latest content and prepends earlier history without moving the reading position', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page, false, false, false, (detail) => {
      if (detail.interaction.id !== 'interaction-cinder') return
      detail.runs[0].events = Array.from({ length: 450 }, (_, index) => ({
        sequence: index + 1,
        occurred_at: startedAt + index,
        interaction_id: detail.interaction.id,
        run_id: detail.runs[0].id,
        rejection_id: null,
        kind: 'client_visible_content',
        payload: {
          text: `Paragraph ${index + 1}\n\n`,
          parts: [{ type: 'text', text: `Paragraph ${index + 1}\n\n` }],
          item: `text:${index + 1}`,
          block_id: `block:${index + 1}`,
          complete: true,
        },
      }))
    })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    await expect(conversation.getByText('Paragraph 450', { exact: true })).toBeInViewport()
    await expect(conversation.getByText('Paragraph 250', { exact: true })).toHaveCount(0)
    await expect.poll(() => distanceFromBottom(conversation)).toBeLessThanOrEqual(2)
    const loader = conversation.getByRole('status', { name: 'Loading earlier events', exact: true })

    const release = fixture.holdNextRead('interaction-cinder')
    await revealLoaderTrackingAnchor(conversation, 'p', 'Paragraph 251')
    await expect(loader).toBeInViewport()
    release()
    await expect(loader).not.toBeInViewport()
    expectAnchorHeld(await stopAnchorTracking(page))

    let failures = 0
    await page.route('**/observations/interactions/interaction-cinder/events?**', async (route) => {
      if (route.request().url().includes('before_sequence') && failures++ === 0)
        await route.fulfill({ status: 503, json: { error: { message: 'Temporary read failure' } } })
      else await route.fallback()
    })
    await revealLoaderTrackingAnchor(conversation, 'p', 'Paragraph 51')
    // 失败后停在原位等待显式重试，而不是在视口顶部反复请求。
    await conversation.getByRole('button', { name: "Couldn't load earlier events · Retry", exact: true }).click()
    await expect(loader).toHaveCount(0)
    expect(failures).toBe(2)
    expectAnchorHeld(await stopAnchorTracking(page))
    await conversation.focus()
    await conversation.press('Control+Home')
    await expect(conversation.getByText('Cinder user question', { exact: true })).toBeInViewport()
    expect(fixture.detailRequests).toHaveLength(1)
    expect(
      fixture.eventRequests
        .filter((url) => url.searchParams.has('before_sequence'))
        .map((url) => url.searchParams.get('before_sequence')),
    ).toEqual(['251', '51'])
  })

  test('expanding or collapsing a detail at the bottom keeps its trigger where the reader clicked', async ({
    page,
  }) => {
    await installObservationFixture(page, false, false, false, (detail) => {
      if (detail.interaction.id !== 'interaction-cinder') return
      const owner = detail.runs[0]
      owner.status = 'waiting_client'
      owner.events = [
        ...owner.events.filter((event) => event.sequence <= 10),
        {
          sequence: 11,
          kind: 'client_tool_handoff',
          payload: {
            tool_id: 'long-input',
            name: 'Bash',
            input: { command: Array.from({ length: 40 }, (_, index) => `echo line-${index + 1}`).join('\n') },
          },
          run_id: owner.id,
          interaction_id: detail.interaction.id,
          rejection_id: null,
          occurred_at: startedAt + 11,
        },
      ]
    })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    const trigger = conversation.locator('[data-activity-kind="tool"]').getByRole('button')
    await expect(trigger).toBeInViewport()
    await expect.poll(() => distanceFromBottom(conversation)).toBeLessThanOrEqual(2)
    const top = async () => (await trigger.boundingBox())?.y ?? Number.NaN
    const before = await top()
    await trigger.click()
    await expect(trigger).toHaveAttribute('aria-expanded', 'true')
    await expect(conversation.getByText('echo line-40', { exact: false })).toBeVisible()
    // 展开的内容长在触发器下方：贴底不能把读者刚点开的内容整段卷走。
    expect(await top()).toBeCloseTo(before, 0)
    await trigger.click()
    await expect(trigger).toHaveAttribute('aria-expanded', 'false')
    expect(await top()).toBeCloseTo(before, 0)
  })

  test('diagnostics follow the latest run and reveal earlier runs as history loads without moving the reading position', async ({
    page,
  }) => {
    // Run 默认折叠，每个只占一行摘要：最新事件页需要覆盖足够多的 Run 才能超出视口，否则会立即补齐全部历史。
    const runCount = 40
    const eventsPerRun = 15
    const lastSequence = runCount * eventsPerRun
    const fixture = await installObservationFixture(page, false, false, false, (detail) => {
      if (detail.interaction.id !== 'interaction-cinder') return
      const base = detail.runs[0]
      const live = base.events.filter((event) => event.sequence > lastSequence)
      detail.runs = Array.from({ length: runCount }, (_, runIndex) => ({
        ...base,
        id: `run-page-${runIndex + 1}`,
        parent_run_id: runIndex === 0 ? null : `run-page-${runIndex}`,
        started_at: startedAt + runIndex * 1_000,
        events: [
          // 交替写入可见输出，让对话足够高，不会在对话页签里为填满视口而提前加载全部历史。
          ...Array.from({ length: eventsPerRun }, (_, index) => {
            const sequence = runIndex * eventsPerRun + index + 1
            return {
              sequence,
              occurred_at: startedAt + runIndex * 1_000 + index,
              interaction_id: detail.interaction.id,
              run_id: `run-page-${runIndex + 1}`,
              rejection_id: null,
              ...(sequence % 2 === 0
                ? {
                    kind: 'client_visible_content',
                    payload: {
                      text: `Paragraph ${sequence}\n\n`,
                      parts: [{ type: 'text', text: `Paragraph ${sequence}\n\n` }],
                      item: `text:${sequence}`,
                      block_id: `block:${sequence}`,
                      complete: true,
                    },
                  }
                : { kind: 'fixture_note', payload: { index: sequence } }),
            }
          }),
          ...(runIndex === runCount - 1 ? live : []),
        ],
      }))
    })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const diagnostics = inspector.getByRole('log', { name: 'Diagnostics' })
    const runRow = (index: number) => diagnostics.locator(`button[data-run="run-page-${index}"]`)
    await expect(runRow(runCount)).toBeInViewport()
    await expect(runRow(runCount)).toHaveAttribute('aria-expanded', 'false')
    await expect(diagnostics.locator('.stream-row[data-sequence]:visible')).toHaveCount(0)
    await expect.poll(() => distanceFromBottom(diagnostics)).toBeLessThanOrEqual(2)
    // 虚拟列表只挂载视口附近的 Run；最新事件页之前的 Run 尚未加载，不会显示成空 Run。
    await expect(diagnostics.locator('button[data-run]')).not.toHaveCount(runCount - 26)
    await expect(runRow(26)).toHaveCount(0)

    // 实时到达的上游尝试只更新折叠的 Run 摘要，阅读位置仍跟随最新内容。
    const liveEvent = (sequence: number, kind: string, payload: Record<string, unknown>) =>
      fixture.emit({
        sequence,
        occurred_at: startedAt + (runCount - 1) * 1_000 + 100 + sequence - lastSequence,
        interaction_id: 'interaction-cinder',
        run_id: `run-page-${runCount}`,
        rejection_id: null,
        kind,
        payload,
      })
    liveEvent(lastSequence + 1, 'target_attempt_started', {
      model_turn_id: 'live-turn',
      attempt_id: 'live-attempt',
      upstream_model: 'live-upstream-model',
      provider_name: 'Live Service',
      protocol: 'openai-responses',
    })
    liveEvent(lastSequence + 2, 'target_attempt_finished', {
      model_turn_id: 'live-turn',
      attempt_id: 'live-attempt',
      status: 'completed',
      duration_ms: 2_800,
      first_token_ms: 800,
      usage: { input_tokens: 600, output_tokens: 100, cache_read_tokens: 320, cache_write_tokens: null },
    })
    await expect(runRow(runCount)).toContainText('live-upstream-model · Live Service')
    await expect(runRow(runCount)).toContainText('First token 800 ms')
    // Attempt completion does not end client delivery: the running Run must not borrow the attempt's speed.
    await expect(runRow(runCount)).not.toContainText('Token speed')
    await expect(runRow(runCount)).toBeInViewport()
    await expect.poll(() => distanceFromBottom(diagnostics)).toBeLessThanOrEqual(2)

    const loader = diagnostics.getByRole('status', { name: 'Loading earlier events', exact: true })
    const release = fixture.holdNextRead('interaction-cinder')
    await revealLoaderTrackingAnchor(diagnostics, 'button[data-run="run-page-27"]', undefined, true)
    await expect(loader).toBeInViewport()
    // 最新事件页（401–600）之前的 Run 尚未加载：续接关系只保留编号。
    await expect(runRow(26)).toHaveCount(0)
    await expect(diagnostics.getByRole('button', { name: 'Continued from R26', exact: true })).toHaveCount(0)
    await expect(diagnostics.getByText('Continued from R26', { exact: true })).toHaveCount(1)
    release()
    await expect(diagnostics.getByRole('button', { name: 'Continued from R26', exact: true })).toHaveCount(1)
    expectAnchorHeld(await stopAnchorTracking(page))
    await expect(loader).not.toBeInViewport()

    // 第二页（201–400）补入的 Run 在列表顶端；回到顶端时下一页仍在读取，已加载的最早 Run 是 R14。
    const releaseSecond = fixture.holdNextRead('interaction-cinder')
    await diagnostics.evaluate((element) => {
      element.scrollTop = 0
    })
    await expect(runRow(14)).toHaveCount(1)
    await expect(runRow(13)).toHaveCount(0)
    await expect(diagnostics.getByText('Continued from R13', { exact: true })).toHaveCount(1)
    await expect(loader).toBeInViewport()
    releaseSecond()
    await expect(loader).toHaveCount(0)
    await diagnostics.evaluate((element) => {
      element.scrollTop = 0
    })
    await expect(runRow(1)).toHaveCount(1)
    expect(
      fixture.eventRequests
        .filter((url) => url.searchParams.has('before_sequence'))
        .map((url) => url.searchParams.get('before_sequence')),
    ).toEqual(['401', '201'])
  })

  test('refreshes unopened previews and new interactions through summaries without fetching details', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' Summary-only live answer',
        parts: [{ type: 'text', text: ' Summary-only live answer' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('Summary-only live answer')
    expect(fixture.summaryRequests.every((url) => url.pathname === '/api/v1/observations/interactions/changes')).toBe(
      true,
    )
    const query = fixture.summaryRequests[0].searchParams
    expect(Number(query.get('end_at')) - Number(query.get('start_at'))).toBe(600_000)
    expect(fixture.detailRequests).toEqual([])

    fixture.addInteraction(
      interaction('interaction-nova', 'root-a', 'interaction-cinder', 'Nova', routeIds.cinder, 'running', 298_000),
    )
    fixture.emit({
      sequence: 12,
      occurred_at: startedAt + 299_100,
      interaction_id: 'interaction-nova',
      run_id: 'run-interaction-nova',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' New child preview',
        parts: [{ type: 'text', text: ' New child preview' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    await expect(node(page, 'Nova', 'running').locator('article')).toContainText('New child preview')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    await expect(node(page, 'Atlas', 'completed')).toBeVisible()
    expect(fixture.summaryRequests.at(-1)?.pathname).toBe('/api/v1/observations/interactions/changes')
    expect(fixture.detailRequests).toEqual([])
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toHaveCount(0)
  })

  test('updates the selected conversation through event pages without fetching detail again', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    const conversation = inspector.getByRole('log', { name: 'Conversation' })
    await expect(conversation).toContainText('Cinder client-visible answer')
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' Ordinary live continuation',
        parts: [{ type: 'text', text: ' Ordinary live continuation' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    await expect(conversation).toContainText('Ordinary live continuation')
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('Ordinary live continuation')
    expect(fixture.detailRequests).toHaveLength(1)
    expect(fixture.summaryRequests.length).toBeGreaterThan(0)
    expect(fixture.eventRequests.at(-1)?.searchParams.get('after_sequence')).toBe('10')

    fixture.emit({
      sequence: 12,
      occurred_at: startedAt + 299_100,
      interaction_id: 'interaction-boreal',
      run_id: 'run-interaction-boreal',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' Sibling summary update',
        parts: [{ type: 'text', text: ' Sibling summary update' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    await expect(node(page, 'Boreal', 'waiting_client').locator('article')).toContainText('Sibling summary update')
    await expect(conversation).toContainText('Ordinary live continuation')
    expect(fixture.detailRequests).toHaveLength(1)
    expect(fixture.summaryRequests.length).toBeGreaterThan(0)
  })

  for (const pending of ['initial', 'live'] as const) {
    for (const action of ['switch', 'close'] as const) {
      test(`${action} prevents a pending ${pending} detail from restoring the previous selection`, async ({ page }) => {
        const fixture = await installObservationFixture(page)
        await page.goto('/logs')
        const inspector = page.getByRole('complementary', { name: 'Observation details' })
        const pendingRead = page.waitForRequest(
          (request) =>
            new URL(request.url()).pathname ===
            `/api/v1/observations/interactions/interaction-cinder${pending === 'live' ? '/events' : ''}`,
        )
        let release: () => void
        if (pending === 'initial') {
          release = fixture.holdNextRead('interaction-cinder')
          await node(page, 'Cinder', 'running').getByRole('heading', { name: 'Cinder', exact: true }).click()
        } else {
          await node(page, 'Cinder', 'running').getByRole('heading', { name: 'Cinder', exact: true }).click()
          await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText(
            'Cinder client-visible answer',
          )
          release = fixture.holdNextRead('interaction-cinder')
          fixture.emit({
            sequence: 11,
            occurred_at: startedAt + 299_000,
            interaction_id: 'interaction-cinder',
            run_id: 'run-interaction-cinder',
            rejection_id: null,
            kind: 'client_visible_content',
            payload: {
              text: ' Delayed Cinder update',
              parts: [{ type: 'text', text: ' Delayed Cinder update' }],
              item: 'text:0',
              block_id: 'block:0',
              complete: true,
            },
          })
        }
        await pendingRead
        if (action === 'switch') {
          await node(page, 'Atlas', 'completed').focus()
          await node(page, 'Atlas', 'completed').press('Enter')
          await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText(
            'Atlas client-visible answer',
          )
        } else await inspector.getByRole('button', { name: 'Close', exact: true }).click()
        const response = page.waitForResponse(
          (item) =>
            new URL(item.url()).pathname ===
            `/api/v1/observations/interactions/interaction-cinder${pending === 'live' ? '/events' : ''}`,
        )
        release()
        await (await response).finished()
        if (pending === 'live')
          await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('Delayed Cinder update')
        if (action === 'switch') {
          await expect(inspector.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
          await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText(
            'Atlas client-visible answer',
          )
          await expect(inspector.getByRole('log', { name: 'Conversation' })).not.toContainText(
            'Cinder client-visible answer',
          )
        } else await expect(inspector).toHaveCount(0)
      })
    }
  }

  test('closing unapplied filters preserves the current project query and restores the applied values', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/projects/default/logs')
    const filters = page.getByRole('button', { name: /^Filters(?: · \d+)?$/ })
    await filters.click()
    const status = page.getByLabel('Status', { exact: true })
    await status.click()
    await page.getByRole('option', { name: 'Running', exact: true }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect.poll(() => fixture.forestRequests.at(-1)?.searchParams.get('status')).toBe('running')
    await expect(filters).toBeFocused()
    await filters.click()
    await page.getByRole('button', { name: 'Clear filters', exact: true }).click()
    await page.getByRole('button', { name: 'Close observation filters' }).click()
    await expect(filters).toBeFocused()
    await page.getByRole('button', { name: 'Older', exact: true }).click()
    await expect.poll(() => fixture.forestRequests.at(-1)?.searchParams.get('end_at')).toBe(String(startedAt - 300_000))
    expect(fixture.forestRequests.at(-1)?.searchParams.get('status')).toBe('running')
    await filters.click()
    await expect(status).toHaveText('Running')
  })

  test('removes a filtered root only when its final matching interaction stops matching', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Filters' }).click()
    await page.getByLabel('Status', { exact: true }).click()
    await page.getByRole('option', { name: 'Running', exact: true }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await expect(node(page, 'Atlas', 'completed')).toBeVisible()
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'run_finished',
      payload: { status: 'completed', delivery: { delivered: true } },
    })
    await expect(page.getByText('No interaction chains match', { exact: true })).toBeVisible()
    expect(fixture.summaryRequests.at(-1)?.searchParams.get('status')).toBe('running')
    expect(fixture.detailRequests).toEqual([])
  })

  test('keeps the canvas mounted and preserves viewport across transient empty filter states', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Filters' }).click()
    await page.getByLabel('Status', { exact: true }).click()
    await page.getByRole('option', { name: 'Running', exact: true }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect(node(page, 'Cinder', 'running')).toBeVisible()

    const viewportTransform = () =>
      page.locator('.svelte-flow__viewport').evaluate((el) => getComputedStyle(el).transform)
    // 等待首次取景完成，确认视口已离开默认原点 (0, 0)
    await expect.poll(viewportTransform).not.toBe('matrix(1, 0, 0, 1, 0, 0)')
    const initialTransform = await viewportTransform()
    await page.locator('.observation-canvas').evaluate((el) => {
      el.setAttribute('data-e2e-canvas-instance', 'initial')
    })

    // 筛选重评短暂归零：显示空态覆盖层，但画布保持挂载且视口不归零
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'run_finished',
      payload: { status: 'completed', delivery: { delivered: true } },
    })
    await expect(page.getByText('No interaction chains match', { exact: true })).toBeVisible()
    await expect(page.locator('.observation-canvas')).toHaveAttribute('data-e2e-canvas-instance', 'initial')
    expect(await viewportTransform()).toBe(initialTransform)

    // 卡片再次匹配回归：复用同一画布实例与原视口，不重置到左上角再滑回中间
    fixture.emit({
      sequence: 12,
      occurred_at: startedAt + 299_500,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'run_started',
      payload: {},
    })
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await expect(page.locator('.observation-canvas')).toHaveAttribute('data-e2e-canvas-instance', 'initial')
    expect(await viewportTransform()).toBe(initialTransform)
  })

  test('hides chains below the default round count and can show all', async ({ page }) => {
    await page.emulateMedia({ colorScheme: 'dark' })
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await expect.poll(() => fixture.forestRequests.at(-1)?.searchParams.get('min_runs')).toBe('2')
    await page.getByRole('button', { name: 'Filters' }).click()
    const slider = page.getByRole('slider', { name: 'Minimum rounds' })
    await expect(slider).toBeVisible()
    const track = page.locator('[data-slot="slider-track"]')
    await expect(track).toBeVisible()
    await expect(page.locator('[data-slot="slider-range"]')).toBeVisible()
    await expect(slider).toHaveAttribute('aria-valuenow', '1')
    await expect(page.getByText('2', { exact: true })).toBeVisible()
    await slider.press('ArrowRight')
    await expect(slider).toHaveAttribute('aria-valuenow', '2')
    await expect(page.getByText('3', { exact: true })).toBeVisible()
    await page.emulateMedia({ colorScheme: 'light' })
    await expect(track).toBeVisible()
    await track.click({ position: { x: 1, y: 2 } })
    await expect(slider).toHaveAttribute('aria-valuenow', '0')
    await page.getByRole('button', { name: 'Clear filters' }).click()
    await expect(slider).toHaveAttribute('aria-valuenow', '0')
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect.poll(() => fixture.forestRequests.at(-1)?.searchParams.has('min_runs')).toBe(false)
  })

  test('keeps a historical root updated through summaries and exposes its migration when inspected', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await page.getByRole('button', { name: /^Choose date and time range:/ }).click()
    await page
      .getByRole('dialog', { name: /^Choose date and time range:/ })
      .getByRole('button', { name: 'Apply', exact: true })
      .click()
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 301_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' Historical chain advanced',
        parts: [{ type: 'text', text: ' Historical chain advanced' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('Historical chain advanced')
    expect(fixture.detailRequests).toEqual([])
    expect(Number(fixture.summaryRequests[0].searchParams.get('end_at'))).toBe(startedAt + 300_000)
    await node(page, 'Cinder', 'running').getByRole('heading', { name: 'Cinder', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(
      inspector.getByRole('button', { name: 'This chain moved to a newer time range · Open latest', exact: true }),
    ).toBeVisible()
    await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText('Historical chain advanced')
    expect(fixture.detailRequests).toHaveLength(1)
  })

  test('a pending direct link cannot override a later canvas selection', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    const release = fixture.holdNextRead('interaction-ember')
    await page.goto('/logs?interaction=interaction-ember')
    await expect.poll(() => fixture.detailRequests.length).toBe(1)
    await node(page, 'Atlas', 'completed').getByRole('heading', { name: 'Atlas', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText('Atlas client-visible answer')
    const response = page.waitForResponse(
      (item) => new URL(item.url()).pathname === '/api/v1/observations/interactions/interaction-ember',
    )
    release()
    await (await response).finished()
    await expect(inspector.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText('Atlas client-visible answer')
  })

  test('reset recovery refreshes an open conversation as well as the forest', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page
      .getByRole('complementary', { name: 'Observation details' })
      .getByRole('log', { name: 'Conversation' })
    await expect(conversation).toContainText('Cinder client-visible answer')
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' Recovered after replay gap',
        parts: [{ type: 'text', text: ' Recovered after replay gap' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    fixture.reset()
    await expect(conversation).toContainText('Recovered after replay gap')
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('Recovered after replay gap')
    expect(fixture.detailRequests).toHaveLength(2)
    expect(fixture.summaryRequests).toEqual([])
  })

  test('a failed root refresh retains the preview and exposes explicit recovery without details', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    let attempts = 0
    await page.route('**/api/v1/observations/interactions/changes', async (route) => {
      attempts += 1
      if (attempts === 1) await route.fulfill({ status: 503, json: { error: 'Summary unavailable' } })
      else await route.fallback()
    })
    await page.goto('/logs')
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' Replayed summary answer',
        parts: [{ type: 'text', text: ' Replayed summary answer' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    const refreshError = page.getByRole('alert').filter({ hasText: 'Request failed' })
    await expect(refreshError).not.toContainText('Summary unavailable')
    await expect(refreshError).toBeVisible()
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('Cinder client-visible answer')
    await refreshError.getByRole('button', { name: 'Retry', exact: true }).click()
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('Replayed summary answer')
    await expect(refreshError).toHaveCount(0)
    expect(fixture.detailRequests).toEqual([])
  })

  test('fills remaining window space and automatically pages failed requests in desktop and mobile lists', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    for (let index = 0; index < 31; index++) {
      fixture.addFailure(
        failedRequest(`list-${index}`, index % 2 === 0 ? 'run' : 'rejection', startedAt + 10_000 + index * 1_000, {
          api_key_name: 'Ops key',
          model_display_name: `Model ${index}`,
          services: [{ id: 'provider-fixture', name: 'Fixture Provider' }],
          error: {
            source: 'upstream',
            code: 'upstream_error',
            message: `Upstream request ${index} closed the connection before the response completed`,
            status_code: 502,
          },
          duration_ms: 1_500 + index,
        }),
      )
    }
    await page.goto('/logs')
    await expect(node(page, 'Atlas', 'completed')).toBeVisible()

    for (const viewport of [
      { width: 1440, height: 1200 },
      { width: 1280, height: 640 },
      { width: 500, height: 800 },
      { width: 320, height: 740 },
    ]) {
      await page.setViewportSize(viewport)
      for (const tab of ['Interaction Chains', 'Client Errors']) {
        await page.getByRole('tab', { name: tab, exact: true }).click()
        await expect
          .poll(() =>
            page.locator('.observation-workspace').evaluate((workspace) => {
              const main = document.querySelector('.shell-main')!
              const bottom = main.getBoundingClientRect().bottom - parseFloat(getComputedStyle(main).paddingBottom)
              return {
                gap: Math.round(bottom - workspace.getBoundingClientRect().bottom),
                overflow: main.scrollHeight - main.clientHeight,
                horizontalOverflow: main.scrollWidth - main.clientWidth,
              }
            }),
          )
          .toEqual({ gap: 0, overflow: 0, horizontalOverflow: 0 })
      }
      // 窄工作区（容器 ≤52rem）以行列表取代表格。
      const failures = page.getByRole(viewport.width <= 500 ? 'list' : 'table', { name: 'Client Errors', exact: true })
      await expect(failures).toBeVisible()
      await scrollListToBottom(failures.getByRole('button').nth(29))
      await expect(failures.getByRole('button')).toHaveCount(31)
      await expect(failures.getByRole('button').nth(29)).toBeInViewport()
      await scrollListToBottom(failures.getByRole('button').last())
      await expect(failures.getByRole('button').last()).toBeInViewport()
      await expect(page.getByText('All 31 shown', { exact: true })).toBeInViewport()
      await expect(page.getByRole('button', { name: 'Load more', exact: true })).toHaveCount(0)
    }
  })

  test('renders the seven failure columns with resolved and unknown values without widening the page', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    const longMessage = `Upstream stream terminated after HTTP 200: ${'unexpected connection reset while streaming '.repeat(30)}end of transcript`
    fixture.addFailure(
      failedRequest('run-platform', 'run', startedAt + 250_000, {
        duration_ms: 2_500,
        api_key_id: 'key-ops',
        api_key_name: 'Ops key',
        model: 'ember-pro',
        model_display_name: 'Ember Pro',
        services: [
          { id: 'provider-ember', name: 'Ember Provider' },
          { id: 'provider-fallback', name: 'Fallback Provider' },
        ],
        error: {
          source: 'platform',
          code: 'run_failed',
          message: 'Model turn ended in failure before any output was committed',
          status_code: null,
        },
        interaction_id: 'interaction-delta',
        root_id: 'root-b',
        run_id: 'run-interaction-delta',
      }),
    )
    fixture.addFailure(
      failedRequest('rejection-decode', 'rejection', startedAt + 200_000, {
        error: { source: null, code: 'invalid_request', message: null, status_code: 400 },
      }),
    )
    fixture.addFailure(
      failedRequest('run-upstream', 'run', startedAt + 150_000, {
        duration_ms: 12_000,
        client: 'codex',
        model: 'zhipu/glm-4.7',
        error: { source: 'upstream', code: 'upstream_error', message: longMessage, status_code: 200 },
      }),
    )
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    const table = page.getByRole('table', { name: 'Client Errors', exact: true })
    await expect(table.getByRole('columnheader')).toHaveText([
      'Time',
      'Type',
      'Client / API key',
      'Model',
      'Provider',
      'Error source',
      'Error',
      'Duration',
    ])

    const rowByTime = (timestamp: number) =>
      table.getByRole('button', { name: logTime(timestamp), exact: true }).locator('xpath=ancestor::tr[1]')
    const platformRow = rowByTime(startedAt + 250_000)
    await expect(platformRow).toContainText('Ops key')
    await expect(platformRow).toContainText('Ember Pro')
    await expect(platformRow).toContainText('Ember Provider, Fallback Provider')
    await expect(platformRow).toContainText('Platform')
    await expect(platformRow).toContainText('Model turn ended in failure before any output was committed')
    await expect(platformRow).toContainText('2.5 s')
    await expect(platformRow).not.toContainText('HTTP')

    const rejectionRow = rowByTime(startedAt + 200_000)
    await expect(rejectionRow).toContainText('Unauthenticated')
    await expect(rejectionRow).toContainText('invalid_request')
    await expect(rejectionRow).toContainText('HTTP 400')
    await expect(rejectionRow.getByText('—', { exact: true })).toHaveCount(4)

    const upstreamRow = rowByTime(startedAt + 150_000)
    await expect(upstreamRow).toContainText('codex')
    await expect(upstreamRow).toContainText('zhipu/glm-4.7')
    await expect(upstreamRow).toContainText('Upstream')
    await expect(upstreamRow).toContainText('HTTP 200')
    await expect(upstreamRow).toContainText('12 s')

    await expect(table.getByRole('button').first()).toHaveText(logTime(startedAt + 250_000))
    await expect(table.getByRole('button').last()).toHaveText(logTime(startedAt + 150_000))
    const boundedRow = await rejectionRow.boundingBox()
    const longRow = await upstreamRow.boundingBox()
    expect(Math.abs(longRow!.height - boundedRow!.height)).toBeLessThanOrEqual(1)

    await page.setViewportSize({ width: 320, height: 740 })
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320)
    const list = page.getByRole('list', { name: 'Client Errors', exact: true })
    await list.getByRole('button').last().click()
    const dialog = page.getByRole('dialog', { name: 'Observation details' })
    await expect(dialog.getByRole('heading', { name: 'Request failed', exact: true, level: 2 })).toBeVisible()
    await expect(dialog.getByText(longMessage, { exact: true })).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320)
    await dialog.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(dialog).toHaveCount(0)
  })

  test('keeps a scrolled failure and its time range on a narrow return', async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 700 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    for (let n = 1; n <= 12; n++) {
      fixture.addFailure(
        failedRequest('scroll-' + n, 'run', startedAt + n * 1000, {
          error: { source: 'upstream', code: 'upstream_error', message: 'Failure ' + n, status_code: 502 },
        }),
      )
    }
    await page.goto('/logs?tab=client-errors')
    const range = page.getByRole('button', { name: 'Choose date and time range' })
    const before = await range.innerText()
    const target = page.getByRole('button', { name: logTime(startedAt + 3000), exact: true })
    await target.scrollIntoViewIfNeeded()
    const position = await target.boundingBox()
    await page.getByText('Failure 3', { exact: true }).filter({ visible: true }).click()
    const panel = page.getByRole('dialog', { name: 'Observation details' })
    await expect(panel).toContainText('Failure 3')
    await panel.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(target).toBeFocused()
    expect(await target.boundingBox()).toEqual(position)
    expect(await range.innerText()).toBe(before)
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320)
  })

  test('compares neighboring failures beside the inspector and returns to the last row', async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    const fixture = await installObservationFixture(page)
    for (const offset of [1000, 2000]) {
      fixture.addFailure(
        failedRequest('compare-' + offset, 'run', startedAt + offset, {
          error: { source: 'upstream', code: 'upstream_error', message: 'Service failure ' + offset, status_code: 502 },
        }),
      )
    }
    await page.goto('/logs?tab=client-errors')
    const time = (offset: number) => page.getByRole('button', { name: logTime(startedAt + offset), exact: true })
    await time(2000).click()
    const panel = page.getByRole('complementary', { name: 'Observation details' })
    await expect(panel).toContainText('Service failure 2000')
    const list = page.getByRole('list', { name: 'Client Errors', exact: true })
    await expect(list.getByText('Service failure 1000', { exact: true })).toBeInViewport()
    await time(1000).press('Enter')
    await expect(panel).toContainText('Service failure 1000')
    await expect(panel).not.toContainText('Service failure 2000')
    await page.keyboard.press('Escape')
    await expect(time(1000)).toBeFocused()
  })

  test('opens an unassociated failure detail with the complete error and no fabricated jump', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    const longError = `Decoding stopped at byte 512: ${'malformed UTF-8 continuation sequence '.repeat(28)}buffer exhausted`
    fixture.addFailure(
      failedRequest('rejection-decode', 'rejection', startedAt + 220_000, {
        error: { source: null, code: 'invalid_request', message: longError, status_code: 400 },
      }),
      {
        events: [
          {
            sequence: 21,
            occurred_at: startedAt + 220_004,
            interaction_id: null,
            run_id: null,
            rejection_id: 'rejection-decode',
            kind: 'request_rejected',
            payload: { stage: 'decode', status_code: 400 },
          },
        ],
      },
    )
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    const rowTime = page
      .getByRole('table', { name: 'Client Errors', exact: true })
      .getByRole('button', { name: logTime(startedAt + 220_000), exact: true })
    await rowTime.click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('heading', { name: 'Rejected Request', exact: true, level: 2 })).toBeVisible()
    await expect(inspector.getByText(longError, { exact: true })).toBeVisible()
    await expect(inspector.getByText('req-rejection-decode', { exact: true })).toBeVisible()
    await expect(inspector.getByText('HTTP 400', { exact: true })).toBeVisible()
    await expect(inspector.getByText('Not captured', { exact: true })).toBeVisible()
    await expect(inspector.getByText('Request rejected', { exact: true })).toBeVisible()
    await expect(inspector.getByRole('button', { name: 'Open interaction', exact: true })).toHaveCount(0)
    await expect(inspector.getByRole('button', { name: 'Debug bundle', exact: true })).toBeVisible()
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(inspector).toHaveCount(0)

    let detailAttempts = 0
    const failDetail = async (route: Route) => {
      detailAttempts += 1
      if (detailAttempts === 1) await route.fulfill({ status: 503, json: { error: 'Failure detail unavailable' } })
      else await route.fallback()
    }
    await page.route('**/api/v1/observations/client-errors/rejection/**', failDetail)
    await rowTime.click()
    const detailError = page.getByRole('alert').filter({ hasText: 'Request failed' })
    await expect(detailError).not.toContainText('Failure detail unavailable')
    await expect(detailError).toBeVisible()
    await expect(inspector.getByText(longError, { exact: true })).toHaveCount(0)
    await detailError.getByRole('button', { name: 'Retry', exact: true }).click()
    await expect(inspector.getByText(longError, { exact: true })).toBeVisible()
    expect(detailAttempts).toBe(2)
    await page.unroute('**/api/v1/observations/client-errors/rejection/**', failDetail)
  })

  test('a wide workspace keeps the inspector bounded and the canvas readable while it is resized', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.setViewportSize({ width: 2560, height: 1440 })
    await installObservationFixture(page)
    await page.goto('/logs')
    const cinder = node(page, 'Cinder', 'running')
    await expect(cinder).toBeVisible()
    await cinder.getByRole('heading', { name: 'Cinder', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('heading', { name: 'Cinder', exact: true, level: 2 })).toBeVisible()
    const workspace = page.locator('.observation-workspace')
    const rem = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize))
    const workspaceBox = (await workspace.boundingBox())!
    // 120rem 容器：新增宽度归工作区，检查器不随 viewport 拉宽。
    expect(workspaceBox.width).toBeGreaterThan(110 * rem)
    const defaultWidth = (await inspector.boundingBox())!.width
    expect(defaultWidth).toBeGreaterThanOrEqual(38 * rem)
    expect(defaultWidth).toBeLessThanOrEqual(48 * rem)

    const cameraBefore = await viewportTransform(page)
    const resize = page.getByRole('slider', { name: 'Resize details panel' })
    await resize.focus()
    for (let step = 0; step < 6; step++) await resize.press('ArrowRight')
    await expect
      .poll(async () => (await inspector.boundingBox())!.width)
      .toBeGreaterThanOrEqual(defaultWidth + 6 * rem - 1)
    const handle = (await resize.boundingBox())!
    await page.mouse.move(handle.x + handle.width / 2, handle.y + handle.height / 2)
    await page.mouse.down()
    await page.mouse.move(handle.x - 1500, handle.y + handle.height / 2, { steps: 4 })
    await page.mouse.up()
    // 拖到极限仍受 56rem 上限约束，画布保留远大于最小宽度的可见区域。
    await expect.poll(async () => (await inspector.boundingBox())!.width).toBeGreaterThan(54 * rem)
    const widest = (await inspector.boundingBox())!
    expect(widest.width).toBeLessThanOrEqual(56 * rem + 1)
    expect(workspaceBox.width - widest.width).toBeGreaterThan(40 * rem)

    // 调整检查器不重置相机；运行中的节点保持可读尺寸与选中详情。
    const cameraAfter = await viewportTransform(page)
    expect(cameraAfter.zoom).toBeCloseTo(cameraBefore.zoom, 5)
    expect(cameraAfter.x).toBeCloseTo(cameraBefore.x, 1)
    expect(cameraAfter.y).toBeCloseTo(cameraBefore.y, 1)
    expect(cameraAfter.zoom).toBeGreaterThanOrEqual(0.9)
    await expect(cinder).toBeInViewport()
    expect((await cinder.boundingBox())!.width).toBeGreaterThan(250)
    await expect(inspector.getByRole('heading', { name: 'Cinder', exact: true, level: 2 })).toBeVisible()
    // 正文独立限宽：对话区域不随检查器无限拉宽。
    const message = inspector.getByRole('log', { name: 'Conversation' }).getByRole('article').first()
    expect((await message.boundingBox())!.width).toBeLessThanOrEqual(58 * rem)

    // 较窄的工作区同样给画布保留最小宽度。
    await page.setViewportSize({ width: 1100, height: 900 })
    await expect
      .poll(async () => (await workspace.boundingBox())!.width - (await inspector.boundingBox())!.width)
      .toBeGreaterThanOrEqual(18 * rem - 1)
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(1100)
  })

  test('narrow failed requests show model, actual error and time first without lateral scrolling', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    const message = `Upstream closed the connection while streaming the response body after ${'many retries '.repeat(12)}`
    fixture.addFailure(
      failedRequest('narrow-run', 'run', startedAt + 250_000, {
        duration_ms: 2_500,
        api_key_name: 'Ops key',
        model_display_name: 'Ember Pro',
        services: [{ id: 'provider-ember', name: 'Ember Provider' }],
        error: { source: 'upstream', code: 'upstream_error', message, status_code: 502 },
      }),
    )
    fixture.addFailure(
      failedRequest('narrow-rejection', 'rejection', startedAt + 200_000, {
        error: { source: null, code: 'invalid_request', message: null, status_code: 400 },
      }),
    )
    await page.goto('/logs')
    for (const width of [390, 320]) {
      await page.setViewportSize({ width, height: 844 })
      await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
      const list = page.getByRole('list', { name: 'Client Errors', exact: true })
      await expect(list).toBeVisible()
      await expect(page.getByRole('table', { name: 'Client Errors', exact: true })).toBeHidden()
      const rows = list.getByRole('listitem')
      const first = rows.first()
      const parts = {
        model: first.getByText('Ember Pro', { exact: true }),
        time: first.getByRole('button', { name: logTime(startedAt + 250_000), exact: true }),
        error: first.getByText(/^Upstream closed the connection/),
        http: first.getByText('HTTP 502', { exact: true }),
        facts: first.getByRole('definition'),
      }
      for (const part of Object.values(parts)) await expect(part.first()).toBeVisible()
      // 识别信息与实际错误位于次要事实之前，且全部落在视口内，不需要横向寻找。
      const boxes = {
        model: (await parts.model.boundingBox())!,
        time: (await parts.time.boundingBox())!,
        error: (await parts.error.boundingBox())!,
        facts: (await parts.facts.first().boundingBox())!,
      }
      expect(boxes.model.y).toBeLessThan(boxes.error.y)
      expect(boxes.error.y).toBeLessThan(boxes.facts.y)
      expect(Math.abs(boxes.time.y - boxes.model.y)).toBeLessThan(boxes.error.y - boxes.model.y)
      for (const box of Object.values(boxes)) {
        expect(box.x).toBeGreaterThanOrEqual(0)
        expect(box.x + box.width).toBeLessThanOrEqual(width)
      }
      await expect(first).toContainText('Ops key')
      await expect(first).toContainText('Ember Provider')
      await expect(first).toContainText('Upstream')
      await expect(first).toContainText('2.5 s')
      // 未知值保持可见，完整 HTTP 状态保留。
      const unknown = rows.nth(1)
      await expect(unknown).toContainText('invalid_request')
      await expect(unknown).toContainText('HTTP 400')
      await expect(unknown).toContainText('Unauthenticated')
      await expect(unknown.getByText('—', { exact: true })).toHaveCount(4)
      expect(await list.evaluate((element) => element.scrollWidth - element.clientWidth)).toBe(0)
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(width)
    }
    await page
      .getByRole('list', { name: 'Client Errors', exact: true })
      .getByRole('button', { name: logTime(startedAt + 250_000), exact: true })
      .click()
    const dialog = page.getByRole('dialog', { name: 'Observation details' })
    await expect(dialog.getByText(message.trim(), { exact: true })).toBeVisible()
  })

  test('returns from a failure to its linked interaction node even after the interaction completed', async ({
    page,
  }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    fixture.addFailure(
      failedRequest('run-ember', 'run', startedAt + 245_000, {
        duration_ms: 4_800,
        api_key_name: 'Ops key',
        client: 'codex',
        model_display_name: 'Ember',
        services: [{ id: 'provider-ember', name: 'Ember Provider' }],
        error: {
          source: 'upstream',
          code: 'upstream_timeout',
          message: 'Upstream request timed out after 4800 ms',
          status_code: 504,
        },
        interaction_id: 'interaction-ember',
        root_id: 'root-c',
        run_id: 'run-interaction-ember',
        debug_status: 'partial',
      }),
      {
        events: [
          {
            sequence: 31,
            occurred_at: startedAt + 240_200,
            interaction_id: 'interaction-ember',
            run_id: 'run-interaction-ember',
            rejection_id: null,
            kind: 'run_finished',
            payload: { status: 'failed', reason: 'upstream_timeout' },
          },
        ],
        trace: {
          trace_id: 'trace-ember',
          enabled: true,
          status: 'partial',
          bytes_written: 4_096,
          event_count: 12,
          reasons: ['Trace stopped when the process restarted.'],
        },
      },
    )
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    await page
      .getByRole('table', { name: 'Client Errors', exact: true })
      .getByRole('button', { name: logTime(startedAt + 245_000), exact: true })
      .click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByText('Upstream request timed out after 4800 ms', { exact: true })).toBeVisible()
    await expect(inspector.getByText('Partial', { exact: true })).toBeVisible()
    await expect(inspector.getByText('Trace stopped when the process restarted.', { exact: true })).toBeVisible()
    await inspector.getByRole('button', { name: 'Open interaction', exact: true }).click()
    await expect(page.getByRole('tab', { name: 'Interaction Chains', exact: true })).toHaveAttribute(
      'aria-selected',
      'true',
    )
    await expect(inspector).toHaveCount(0)
    const emberNode = node(page, 'Ember', 'completed')
    await expect(emberNode).toBeVisible()
    await expect(emberNode).toBeInViewport()
    await expect
      .poll(async () => {
        const target = await emberNode.boundingBox()
        const viewport = await page.locator('.svelte-flow__pane').boundingBox()
        if (!target || !viewport) return Number.POSITIVE_INFINITY
        return Math.hypot(
          target.x + target.width / 2 - viewport.x - viewport.width / 2,
          target.y + target.height / 2 - viewport.y - viewport.height / 2,
        )
      })
      .toBeLessThan(32)
    await emberNode.click()
    await expect(inspector.getByRole('heading', { name: 'Ember', exact: true, level: 2 })).toBeVisible()
    await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText('Ember client-visible answer')
  })

  test('hides a zero-output terminal failure from chains and reveals it from the failed request', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    const flint = interaction(
      'interaction-flint',
      'root-a',
      'interaction-atlas',
      'Flint',
      routeIds.delta,
      'interrupted',
      280_000,
    )
    flint.failed_request = true
    flint.client_output_delivered = false
    flint.output = contentOf('')
    fixture.addInteraction(flint)
    fixture.addFailure(
      failedRequest('run-flint', 'run', startedAt + 280_000, {
        duration_ms: 1_334,
        client: 'codex',
        error: { source: 'upstream', code: 'protocol_lossy_rejected', message: null, status_code: 422 },
        interaction_id: 'interaction-flint',
        root_id: 'root-a',
        run_id: 'run-interaction-flint',
      }),
    )
    await page.goto('/logs')
    await expect(node(page, 'Flint', 'interrupted')).toHaveCount(0)
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    await page
      .getByRole('table', { name: 'Client Errors', exact: true })
      .getByRole('button', { name: logTime(startedAt + 280_000), exact: true })
      .click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('button', { name: 'Open interaction', exact: true })).toBeVisible()
    await inspector.getByRole('button', { name: 'Open interaction', exact: true }).click()
    await expect(page.getByRole('tab', { name: 'Interaction Chains', exact: true })).toHaveAttribute(
      'aria-selected',
      'true',
    )
    await expect(inspector).toHaveCount(0)
    await expect(node(page, 'Flint', 'failed')).toBeVisible()
    await expect(node(page, 'Flint', 'failed')).toBeInViewport()
  })

  test('keeps a failure that delivered client output visible and labels it failed', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    const granite = interaction(
      'interaction-granite',
      'root-a',
      'interaction-atlas',
      'Granite',
      routeIds.delta,
      'interrupted',
      200_000,
    )
    granite.failed_request = true
    granite.client_output_delivered = true
    fixture.addInteraction(granite)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    const graniteNode = node(page, 'Granite', 'failed')
    await expect(graniteNode).toBeVisible()
    await graniteNode.click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('heading', { name: 'Granite', exact: true, level: 2 })).toBeVisible()
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    await expect(inspector.getByRole('definition').filter({ hasText: 'Failed' })).toBeVisible()
  })

  test('separates completed state from failed history and distinguishes delivered output without text', async ({
    page,
  }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    const opal = interaction(
      'interaction-opal',
      'root-a',
      'interaction-atlas',
      'Opal',
      routeIds.delta,
      'completed',
      270_000,
    )
    opal.failed_request = true
    opal.client_output_delivered = true
    opal.output = contentOf('\n')
    fixture.addInteraction(opal)
    const quartz = interaction(
      'interaction-quartz',
      'root-a',
      'interaction-atlas',
      'Quartz',
      routeIds.delta,
      'running',
      275_000,
    )
    quartz.client_output_delivered = false
    quartz.output = contentOf(' \t\r\n')
    fixture.addInteraction(quartz)

    await page.goto('/logs')
    const opalNode = page.getByRole('button', { name: /^Opal, Completed, earlier request failed$/i })
    await expect(opalNode).toBeVisible()
    await expect(opalNode.getByText('Completed', { exact: true })).toBeVisible()
    await expect(opalNode.getByText('Earlier request failed', { exact: true })).toBeVisible()
    const deliveredPreview = opalNode.getByRole('button', { name: 'Model output', exact: true })
    const deliveredEmpty = observation_output_delivered_no_text({}, { locale: 'en-US' })
    await expect(deliveredPreview).toContainText(deliveredEmpty)
    await deliveredPreview.click()
    await expect(page.getByRole('tooltip')).toContainText(deliveredEmpty)
    await page.keyboard.press('Escape')

    const undeliveredPreview = node(page, 'Quartz', 'running').getByRole('button', {
      name: 'Model output',
      exact: true,
    })
    await expect(undeliveredPreview).toContainText(observation_no_visible_output({}, { locale: 'en-US' }))

    fixture.emit({
      sequence: 41,
      occurred_at: startedAt + 285_000,
      interaction_id: opal.id,
      run_id: `run-${opal.id}`,
      rejection_id: null,
      kind: 'client_visible_content',
      payload: { text: '    const original = 1;\n', item: 'text:0', block_id: 'block:0', complete: true },
    })
    await expect(deliveredPreview.locator('pre code')).toHaveText('const original = 1;\n')
    await expect(deliveredPreview).not.toContainText(deliveredEmpty)
  })

  test('a zero-output terminal failure stays hidden when live events update it', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    const flint = interaction(
      'interaction-flint',
      'root-a',
      'interaction-atlas',
      'Flint',
      routeIds.delta,
      'interrupted',
      280_000,
    )
    flint.failed_request = true
    flint.client_output_delivered = false
    flint.output = contentOf('')
    fixture.addInteraction(flint)
    await page.goto('/logs')
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await expect(node(page, 'Flint', 'interrupted')).toHaveCount(0)
    fixture.emit({
      sequence: 30,
      occurred_at: startedAt + 285_000,
      interaction_id: 'interaction-flint',
      run_id: 'run-interaction-flint',
      rejection_id: null,
      kind: 'request_failed',
      payload: {},
    })
    await expect(node(page, 'Flint', 'interrupted')).toHaveCount(0)
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await expect(page.getByLabel('Retry')).toHaveCount(0)
  })

  test('a deep link reveals a hidden zero-output failure and opens its inspector', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    const flint = interaction(
      'interaction-flint',
      'root-a',
      'interaction-atlas',
      'Flint',
      routeIds.delta,
      'interrupted',
      280_000,
    )
    flint.failed_request = true
    flint.client_output_delivered = false
    flint.output = contentOf('')
    fixture.addInteraction(flint)
    await page.goto('/logs?interaction=interaction-flint')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('heading', { name: 'Flint', exact: true, level: 2 })).toBeVisible()
    await expect(node(page, 'Flint', 'failed')).toBeVisible()
  })

  test('pages and refreshes failed requests without duplicating equal-timestamp rows', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    for (let index = 0; index < 29; index++) {
      fixture.addFailure(
        failedRequest(`page-${index}`, 'run', startedAt + 60_000 + index * 1_000, {
          api_key_name: 'Ops key',
          error: {
            source: 'platform',
            code: 'run_failed',
            message: `Platform request ${index} failed`,
            status_code: null,
          },
          duration_ms: 3_000 + index,
        }),
      )
    }
    fixture.addFailure(
      failedRequest('boundary-rejection', 'rejection', startedAt + 50_000, {
        error: {
          source: null,
          code: 'invalid_request',
          message: 'Boundary rejection failed before admission',
          status_code: 400,
        },
      }),
    )
    fixture.addFailure(
      failedRequest('boundary-run', 'run', startedAt + 50_000, {
        client: 'codex',
        error: {
          source: 'upstream',
          code: 'upstream_error',
          message: 'Boundary run failed after admission',
          status_code: 500,
        },
        duration_ms: 9_000,
      }),
    )
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    const table = page.getByRole('table', { name: 'Client Errors', exact: true })
    await expect(table.getByRole('button')).toHaveCount(30)
    const tab = page.getByRole('tab', { name: 'Client Errors', exact: true })
    await expect(tab).toHaveAccessibleDescription('31')
    await expect(page.getByRole('tablist').locator('[data-slot="badge"]')).toHaveText('31')
    await expect(page.getByText('Showing 30 / 31', { exact: true })).toBeVisible()
    await expect(table.getByRole('button', { name: logTime(startedAt + 50_000), exact: true })).toHaveCount(1)

    await expect(page.getByRole('button', { name: 'Load more', exact: true })).toHaveCount(0)
    const release = fixture.holdNextFailureRead()
    try {
      await scrollListToBottom(table)
      await expect(page.getByText('Loading more…', { exact: true })).toBeVisible()
      await scrollListToBottom(table)
      await expect(tab).toHaveAccessibleDescription('31')
      expect(fixture.failureRequests.filter((url) => url.searchParams.has('cursor'))).toHaveLength(1)
    } finally {
      release()
    }
    await expect(table.getByRole('button')).toHaveCount(31)
    await expect(tab).toHaveAccessibleDescription('31')
    await expect(page.getByText('All 31 shown', { exact: true })).toBeVisible()
    await expect(page.getByRole('button', { name: 'Load more', exact: true })).toHaveCount(0)
    const boundaryRows = table
      .getByRole('row')
      .filter({ has: page.getByRole('button', { name: logTime(startedAt + 50_000), exact: true }) })
    await expect(boundaryRows).toHaveCount(2)
    await expect(boundaryRows.filter({ hasText: 'Unauthenticated' })).toHaveCount(1)
    await expect(boundaryRows.filter({ hasText: 'codex' })).toHaveCount(1)

    await page.getByRole('button', { name: 'Refresh and pin the latest time range' }).click()
    await expect(table.getByRole('button')).toHaveCount(30)
    await expect(page.getByText('Showing 30 / 31', { exact: true })).toBeInViewport()
    // 同一帧内滚到底并离开，隐藏列表不得发出下一页请求。
    await table.evaluate((element) => {
      const viewport = element.closest('[data-scroll-area-viewport]')!
      viewport.scrollTop = viewport.scrollHeight
      Array.from(document.querySelectorAll<HTMLElement>('[role="tab"]'))
        .find((el) => el.textContent?.trim() === 'Interaction Chains')!
        .click()
    })
    await expect(table).toBeHidden()
    await expect(node(page, 'Atlas', 'completed')).toBeVisible()
    expect(fixture.failureRequests.filter((url) => url.searchParams.has('cursor'))).toHaveLength(1)
  })

  test('separates the empty, failed, and loading states of the failed request list', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    await expect(page.getByText('No client errors', { exact: true })).toBeVisible()
    const badge = page.getByRole('tablist').locator('[data-slot="badge"]')
    const summary = page.getByRole('status').filter({ hasText: /^(All |Showing )/ })
    await expect(badge).toHaveCount(0)
    await expect(summary).toHaveCount(0)
    await expect(
      page.getByText('No failed or rejected requests match this time range and these filters.', { exact: true }),
    ).toBeVisible()
    await expect(page.getByRole('table', { name: 'Client Errors', exact: true })).toHaveCount(0)

    fixture.addFailure(
      failedRequest('state-run', 'run', startedAt + 90_000, {
        client: 'codex',
        error: {
          source: 'upstream',
          code: 'upstream_error',
          message: 'Only failure while checking states',
          status_code: 500,
        },
        duration_ms: 2_000,
      }),
    )
    let listAttempts = 0
    const failList = async (route: Route) => {
      listAttempts += 1
      if (listAttempts === 1) await route.fulfill({ status: 503, json: { error: 'Failed requests unavailable' } })
      else await route.fallback()
    }
    await page.route('**/api/v1/observations/client-errors?**', failList)
    await page.getByRole('button', { name: 'Refresh and pin the latest time range' }).click()
    const listError = page.getByRole('alert').filter({ hasText: 'Request failed' })
    await expect(listError).not.toContainText('Failed requests unavailable')
    await expect(listError).toBeVisible()
    await expect(badge).toHaveCount(0)
    await expect(summary).toHaveCount(0)
    await expect(page.getByText('No client errors', { exact: true })).toHaveCount(0)
    await listError.getByRole('button', { name: 'Retry', exact: true }).click()
    const table = page.getByRole('table', { name: 'Client Errors', exact: true })
    await expect(table.getByRole('button')).toHaveCount(1)
    await expect(listError).toHaveCount(0)
    await page.unroute('**/api/v1/observations/client-errors?**', failList)

    const release = fixture.holdNextFailureRead()
    await page.getByRole('button', { name: 'Refresh and pin the latest time range' }).click()
    await expect(page.getByText('Loading client errors…', { exact: true })).toBeVisible()
    await expect(badge).toHaveCount(0)
    await expect(summary).toHaveCount(0)
    await expect(page.getByText('No client errors', { exact: true })).toHaveCount(0)
    await expect(table.getByRole('button')).toHaveCount(0)
    release()
    await expect(table.getByRole('button')).toHaveCount(1)
  })

  test('client error filters distinguish a local rejection from an upstream failure with the same status', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    fixture.addFailure(
      failedRequest('invalid-model', 'run', startedAt + 1_000, {
        type: 'rejected',
        error: { message: 'Model not permitted', status_code: 400 },
      }),
    )
    fixture.addFailure(
      failedRequest('upstream-bad-request', 'run', startedAt + 2_000, {
        type: 'failed',
        error: { source: 'upstream', message: 'Upstream returned 400', status_code: 400 },
      }),
    )
    await page.goto('/projects/default/logs?tab=client-errors')
    const table = page.getByRole('table', { name: 'Client Errors' })
    await expect(table.getByRole('row').filter({ hasText: 'Model not permitted' })).toContainText('Rejected Request')
    await expect(table.getByRole('row').filter({ hasText: 'Upstream returned 400' })).toContainText('Failed Request')
    await page.getByRole('button', { name: 'Filters' }).click()
    await page.getByLabel('Type', { exact: true }).click()
    await page.getByRole('option', { name: 'Rejected Request' }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect.poll(() => fixture.failureRequests.at(-1)?.searchParams.get('type')).toBe('rejected')
    expect(fixture.failureRequests.at(-1)?.searchParams.get('project_id')).toBe('default')
    await expect(table).not.toContainText('Upstream returned 400')
    await expect(table).toContainText('Model not permitted')
    await expect.poll(() => new URL(page.url()).searchParams.get('type')).toBe('rejected')
    await page.reload()
    await expect(table).toContainText('Model not permitted')
    await expect(table).not.toContainText('Upstream returned 400')
  })

  test('a failure between clock ticks becomes visible live without moving an applied fixed range', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    fixture.addFailure(
      failedRequest('run-steady', 'run', startedAt + 150_000, {
        client: 'codex',
        error: {
          source: 'upstream',
          code: 'upstream_error',
          message: 'Steady failure already inside the window',
          status_code: 502,
        },
        duration_ms: 4_000,
      }),
    )
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    const table = page.getByRole('table', { name: 'Client Errors', exact: true })
    const rowByTime = (timestamp: number) =>
      table.getByRole('button', { name: logTime(timestamp), exact: true }).locator('xpath=ancestor::tr[1]')
    await expect(table.getByRole('button', { name: logTime(startedAt + 150_000), exact: true })).toBeVisible()

    // The browser clock advances into the gap between two window advances; the rejection starts
    // and ends between two clock ticks, still at or before the browser's current time.
    await page.clock.setFixedTime(startedAt + 301_500)
    const rejectedAt = startedAt + 300_400
    fixture.addFailure(
      failedRequest('rejection-fresh', 'rejection', rejectedAt, {
        error: {
          source: null,
          code: 'rate_limited',
          message: 'Fresh rejection between two clock ticks',
          status_code: 429,
        },
      }),
    )
    fixture.emit({
      sequence: 11,
      occurred_at: rejectedAt,
      interaction_id: null,
      run_id: null,
      rejection_id: 'rejection-fresh',
      kind: 'request_rejected',
      payload: { stage: 'admission', status_code: 429 },
    })
    await expect(table.getByRole('button', { name: logTime(rejectedAt), exact: true })).toBeVisible()
    await expect(rowByTime(rejectedAt)).toContainText('Fresh rejection between two clock ticks')
    await expect(page.getByText('All 2 shown', { exact: true })).toBeVisible()

    // An applied fixed range keeps its exact bounds and never absorbs newer failures.
    await page.getByRole('button', { name: /^Choose date and time range:/ }).click()
    const dialog = page.getByRole('dialog', { name: /^Choose date and time range:/ })
    await setEndpoint(dialog, 'Start', localRangeValue(60_000))
    await setEndpoint(dialog, 'End', localRangeValue(180_000))
    await dialog.getByRole('button', { name: 'Apply', exact: true }).click()
    await expect(dialog).toBeHidden()
    await expect
      .poll(() => {
        const params = fixture.failureRequests.at(-1)?.searchParams
        return [Number(params?.get('start_at')), Number(params?.get('end_at'))]
      })
      .toEqual([startedAt + 60_000, startedAt + 180_000])
    await expect(table.getByRole('button', { name: logTime(startedAt + 150_000), exact: true })).toBeVisible()
    await expect(table.getByRole('button', { name: logTime(rejectedAt), exact: true })).toHaveCount(0)

    const failedAt = startedAt + 301_000
    fixture.addFailure(
      failedRequest('run-fresh', 'run', failedAt, {
        error: {
          source: 'platform',
          code: 'run_failed',
          message: 'Later failure must not move the fixed range',
          status_code: null,
        },
      }),
    )
    fixture.emit({
      sequence: 12,
      occurred_at: failedAt,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'run_finished',
      payload: { status: 'failed', reason: 'upstream_timeout' },
    })
    await expect(table.getByRole('button', { name: logTime(failedAt), exact: true })).toHaveCount(0)
    await expect(table.getByRole('button', { name: logTime(rejectedAt), exact: true })).toHaveCount(0)
    await expect(table.getByRole('button', { name: logTime(startedAt + 150_000), exact: true })).toBeVisible()
  })

  test('switching tabs or filters reloads failed requests from the advanced clock without moving a fixed range', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    fixture.addFailure(
      failedRequest('run-baseline', 'run', startedAt + 150_000, {
        client: 'codex',
        error: {
          source: 'upstream',
          code: 'upstream_error',
          message: 'Baseline failure inside the loaded window',
          status_code: 502,
        },
        duration_ms: 3_000,
      }),
    )
    // Pausing before the first load freezes the one-second interval: the live window cannot advance itself.
    await page.clock.pauseAt(startedAt + 300_000)
    await page.goto('/logs')
    await expect.poll(() => fixture.forestRequests.length).toBeGreaterThanOrEqual(1)

    // The browser clock moves between two ticks; a rejection finishes before the browser's now, without any stream event.
    await page.clock.setSystemTime(startedAt + 301_000)
    const rejectedAt = startedAt + 300_400
    fixture.addFailure(
      failedRequest('rejection-tab', 'rejection', rejectedAt, {
        error: {
          source: null,
          code: 'rate_limited',
          message: 'Rejection that finished between two clock ticks',
          status_code: 429,
        },
      }),
    )
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    const table = page.getByRole('table', { name: 'Client Errors', exact: true })
    await expect(table.getByRole('button', { name: logTime(rejectedAt), exact: true })).toBeVisible()
    await expect(page.getByText('All 2 shown', { exact: true })).toBeVisible()
    expect(Number(fixture.failureRequests[0].searchParams.get('end_at'))).toBeGreaterThan(rejectedAt)

    // Re-applying filters re-queries from the same advanced clock, not the stale window end.
    await page.clock.setSystemTime(startedAt + 302_000)
    const filteredAt = startedAt + 301_600
    fixture.addFailure(
      failedRequest('run-filter', 'run', filteredAt, {
        error: {
          source: 'platform',
          code: 'run_failed',
          message: 'Failure that finished after the tab switch',
          status_code: null,
        },
      }),
    )
    await page.getByRole('button', { name: 'Filters' }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect(table.getByRole('button', { name: logTime(filteredAt), exact: true })).toBeVisible()
    await expect(page.getByText('All 3 shown', { exact: true })).toBeVisible()
    // Freshness is proven with timers paused; let the filter sheet finish closing.
    await page.clock.resume()

    // An applied fixed range keeps its exact bounds and never absorbs newer failures.
    await page.getByRole('button', { name: /^Choose date and time range:/ }).click()
    const dialog = page.getByRole('dialog', { name: /^Choose date and time range:/ })
    await setEndpoint(dialog, 'Start', localRangeValue(60_000))
    await setEndpoint(dialog, 'End', localRangeValue(180_000))
    await dialog.getByRole('button', { name: 'Apply', exact: true }).click()
    await expect(dialog).toBeHidden()
    await expect
      .poll(() => {
        const params = fixture.failureRequests.at(-1)?.searchParams
        return [Number(params?.get('start_at')), Number(params?.get('end_at'))]
      })
      .toEqual([startedAt + 60_000, startedAt + 180_000])
    await expect(table.getByRole('button', { name: logTime(startedAt + 150_000), exact: true })).toBeVisible()
    await expect(table.getByRole('button', { name: logTime(rejectedAt), exact: true })).toHaveCount(0)
    await expect(table.getByRole('button', { name: logTime(filteredAt), exact: true })).toHaveCount(0)
  })

  test('opens and closes failure details by keyboard and inside fullscreen', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    fixture.addFailure(
      failedRequest('run-keyboard', 'run', startedAt + 130_000, {
        client: 'codex',
        error: { source: 'upstream', code: 'upstream_error', message: 'Keyboard navigation failure', status_code: 502 },
        duration_ms: 2_000,
      }),
    )
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Client Errors', exact: true }).click()
    const rowTime = page
      .getByRole('table', { name: 'Client Errors', exact: true })
      .getByRole('button', { name: logTime(startedAt + 130_000), exact: true })
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await rowTime.focus()
    await page.keyboard.press('Enter')
    await expect(inspector.getByRole('heading', { name: 'Request failed', exact: true, level: 2 })).toBeVisible()
    await expect(inspector.getByText('Keyboard navigation failure', { exact: true })).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(inspector).toHaveCount(0)
    await expect(rowTime).toBeFocused()

    await page.getByRole('button', { name: 'Enter fullscreen', exact: true }).click()
    await expect(page.getByRole('button', { name: 'Exit fullscreen', exact: true })).toBeVisible()
    await rowTime.click()
    await expect(inspector.getByRole('heading', { name: 'Request failed', exact: true, level: 2 })).toBeVisible()
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(inspector).toHaveCount(0)
    await expect(page.getByRole('button', { name: 'Exit fullscreen', exact: true })).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(page.getByRole('button', { name: 'Enter fullscreen', exact: true })).toBeVisible()
  })

  test('keeps an interjected user input on the user side before the next model response', async ({ page }) => {
    const input =
      '<system-notice>\nUser interjection during work: priority; supersedes conflicting prior instructions. Re-read; ensure current work reflects user intent.\n</system-notice>\n所有平台id 统一更换，包括 artifact id，所有 agent 可见id 以及外壳一起改'
    await installObservationFixture(page, false, false, false, (detail) => {
      if (detail.interaction.id !== 'interaction-atlas') return
      const first = detail.runs[0]
      detail.runs.push({
        ...first,
        id: 'run-interjection',
        parent_run_id: first.id,
        started_at: first.started_at + 1000,
        events: [
          {
            sequence: 20,
            occurred_at: first.started_at + 1000,
            interaction_id: detail.interaction.id,
            run_id: 'run-interjection',
            rejection_id: null,
            kind: 'user_input_recorded',
            payload: {
              text: input,
              parts: [{ type: 'text', text: input }],
              item: 'text:0',
              block_id: 'block:0',
              complete: true,
            },
          },
          {
            sequence: 21,
            occurred_at: first.started_at + 1001,
            interaction_id: detail.interaction.id,
            run_id: 'run-interjection',
            rejection_id: null,
            kind: 'client_visible_content',
            payload: {
              text: '范围扩大为所有平台生成的 ID。',
              parts: [{ type: 'text', text: '范围扩大为所有平台生成的 ID。' }],
              item: 'text:0',
              block_id: 'block:0',
              complete: true,
            },
          },
        ],
      })
    })
    await page.goto('/logs?interaction=interaction-atlas')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    const users = conversation.getByRole('article', { name: 'You', exact: true })
    await expect(users).toHaveCount(2)
    await expect(users.last()).toContainText('所有平台id 统一更换，包括 artifact id，所有 agent 可见id 以及外壳一起改')
    await expect(conversation.getByRole('article', { name: 'Atlas', exact: true }).last()).toContainText(
      '范围扩大为所有平台生成的 ID。',
    )
    expect(
      await conversation
        .getByRole('article')
        .evaluateAll((articles) => articles.map((article) => article.getAttribute('aria-label'))),
    ).toEqual(['You', 'Atlas', 'You', 'Atlas'])
    await page.setViewportSize({ width: 390, height: 740 })
    await page.emulateMedia({ colorScheme: 'dark' })
    await users.last().scrollIntoViewIfNeeded()
    await expect(users.last()).toBeVisible()
    await expect(users.last()).toContainText('所有平台id 统一更换，包括 artifact id，所有 agent 可见id 以及外壳一起改')
  })

  test('switches cache diagnostics and timeline together without losing the expanded run', async ({ page }) => {
    await installObservationFixture(page, false, true, false, (detail) => {
      const run = detail.runs[0]
      run.usage = { ...run.usage, input_tokens: 20, cache_read_tokens: 80, cache_write_tokens: 10 }
      run.prefix_diagnostics = [
        {
          checkpoint: 'prefix_diagnostics',
          controls_hash_prefix: 'fedcba9876543210',
          total_items: 28,
          total_units: 40,
          matched_prefix_units: null,
          divergence_item_index: null,
          affinity_source: 'continuation',
          trajectory_epoch: 0,
          provider_switched: false,
          protected_reasoning_stripped_count: 0,
          configuration_updates_removed_count: 0,
          mid_conv_system_downgraded_count: null,
          inline_boundary_preserved: false,
          continuation_trimmed_items: 25,
        },
      ]
      const rows: Array<[string, Record<string, unknown>]> = [
        ['run_admitted', {}],
        ['model_turn_started', {}],
        [
          'target_attempt_started',
          { attempt_id: 'a', provider_name: 'Antigravity Antigravity OAuth', upstream_model: 'cinder-pro' },
        ],
        [
          'target_attempt_finished',
          {
            attempt_id: 'a',
            status: 'completed',
            first_token_ms: 600,
            duration_ms: 4210,
            usage: { output_tokens: 86 },
          },
        ],
        ['model_turn_finished', { status: 'completed' }],
        ['run_state_changed', { status: 'waiting_client' }],
      ]
      run.events = rows.map(([kind, payload], index) => ({
        ...run.events[0],
        sequence: index + 1,
        occurred_at: run.started_at + index * 1100,
        kind,
        payload,
      }))
    })
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const head = inspector.locator('button[data-run="run-interaction-cinder"]')
    await expect(head).toContainText('Cache read 80')
    await head.click()
    const panel = inspector.locator('[data-prefix-diagnostics]')
    await expect(panel).toContainText('80%')
    await expect(panel).toContainText('Resumed · 28 items (25 not resent)')
    await expect(head).not.toContainText('Cache read')
    await expect(head).not.toContainText('Cache write')
    await expect(head).not.toContainText('Cinder')
    await expect(head).not.toContainText('—')
    await expect(head).toContainText('Antigravity OAuth')
    await expect(head).toContainText('600 ms')
    await expect(inspector.locator('ol.branch').first()).not.toContainText('Antigravity OAuth')
    await expect(inspector.locator('ol.branch').first()).not.toContainText('600 ms')
    await expect(inspector.getByText(routeIds.cinder, { exact: true })).toBeHidden()
    await expect(panel).not.toContainText('No baseline')
    await expect(inspector).not.toContainText('Antigravity Antigravity')
    await expect(inspector).toContainText('Waiting for the next client request')
    const transitions = inspector.locator('button[data-group="transition"]')
    await expect(transitions).toHaveCount(2)
    await transitions.first().click()
    await expect(inspector.locator('.stream-row[data-sequence="1"]')).toBeVisible()
    await inspector.getByRole('radio', { name: 'Professional' }).click()
    await expect(panel).toContainText('fedcba9876543210')
    await expect(head).not.toContainText('Cache read')
    await expect(head).not.toContainText('—')
    await expect(inspector.getByText(routeIds.cinder, { exact: true })).toHaveCSS('text-overflow', 'ellipsis')
    await expect(inspector.getByText(routeIds.cinder, { exact: true })).toHaveCSS('display', 'block')
    await expect(panel).toContainText('Not measured')
    await expect(transitions).toHaveCount(0)
    await expect(inspector.locator('.stream-row[data-sequence]')).toHaveCount(6)
    await inspector.locator('.stream-row[data-sequence="3"]').click()
    await expect(inspector.locator('pre:visible')).toContainText('Antigravity Antigravity OAuth')
  })

  test('opens readable conversation bubbles while retaining raw events in diagnostics', async ({ page }) => {
    await installObservationFixture(page, false, true)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    const atlas = node(page, 'Atlas', 'completed')
    const cardUsage = atlas.getByLabel('Reported usage')
    await expect(cardUsage.getByTitle('Input')).toContainText('600')
    await expect(cardUsage.getByTitle('Output')).toContainText('86')
    await expect(cardUsage.getByTitle('Cache read')).toContainText('320')
    await expect(cardUsage.getByTitle('Cache write')).toContainText('—')
    await expect(cardUsage).not.toContainText('RSN')

    await atlas.getByRole('heading', { name: 'Atlas', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    const conversation = inspector.getByRole('log', { name: 'Conversation' })
    await expect(conversation.getByRole('article', { name: 'You', exact: true })).toContainText('Atlas user question')
    await expect(conversation.getByRole('article', { name: 'Atlas', exact: true })).toContainText(
      'Atlas client-visible answer',
    )
    await expect(inspector.getByText('run-interaction-atlas', { exact: true })).toBeHidden()
    await expect(inspector.getByText('retained diagnostic record', { exact: false })).toBeHidden()
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const diagnostics = inspector.getByRole('tabpanel', { name: 'Diagnostics', exact: true })
    // 交互 ID 在概览中常驻可复制；行内展示用量摘要。
    await expect(diagnostics.getByText('interaction-atlas', { exact: true })).toBeVisible()
    const runRow = diagnostics.locator('button[data-run="run-interaction-atlas"]')
    await expect(runRow).toContainText('Input 600')
    await expect(runRow).toContainText('Output 86')
    await expect(runRow).toContainText('Cache read 320')
    // 未报告的用量不冒充零值，摘要不为它预留空位。
    await expect(runRow).not.toContainText('Cache write')
    await expect(runRow).toHaveAttribute('aria-expanded', 'false')
    await expect(inspector.getByText('run-interaction-atlas', { exact: true })).toBeHidden()
    await runRow.click()
    await expect(runRow).toHaveAttribute('aria-expanded', 'true')
    await expect(inspector.getByText('run-interaction-atlas', { exact: true })).toBeHidden()
    await inspector.getByRole('radio', { name: 'Professional' }).click()
    await expect(inspector.getByText('run-interaction-atlas', { exact: true })).toBeVisible()
    await expect(diagnostics.getByText(/Reasoning/)).toHaveCount(0)
    await inspector.getByRole('tab', { name: 'Conversation', exact: true }).click()
    await expect(conversation.getByRole('article', { name: 'Atlas', exact: true })).toContainText(
      'Atlas client-visible answer',
    )
    await expect(inspector.getByText('run-interaction-atlas', { exact: true })).toBeHidden()
  })

  test('keeps diagnostic events readable while disclosing complete raw data and identifiers on demand', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page, false, true)
    const events: ObservationEvent[] = [
      {
        sequence: 11,
        occurred_at: startedAt + 299_000,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'run_admitted',
        payload: {},
      },
      {
        sequence: 12,
        occurred_at: startedAt + 299_100,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'checkpoint',
        payload: { stage: 'model_turn' },
      },
      {
        sequence: 13,
        occurred_at: startedAt + 299_200,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'retained_tail_associated',
        payload: {
          source_run_id: 'run-interaction-atlas',
          source_interaction_id: 'interaction-atlas',
          status: 'inferred',
          matched_units: 7,
          matched_bytes: 283,
          input_start: 2,
          candidate_count: 1,
        },
      },
      {
        sequence: 14,
        occurred_at: startedAt + 299_300,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'future_observation_event',
        payload: { opaque: { values: [false, null, 0, 'uninterpreted payload'] }, status: 'future_status' },
      },
    ]
    for (const event of events) fixture.emit(event, 'Cinder client-visible answer')
    await page.goto('/logs')
    await node(page, 'Cinder', 'running').getByRole('heading', { name: 'Cinder', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    const diagnosticsTab = inspector.getByRole('tab', { name: 'Diagnostics', exact: true })
    await diagnosticsTab.click()
    const diagnostics = inspector.getByRole('tabpanel', { name: 'Diagnostics', exact: true })
    const rows = diagnostics.locator('.stream-row[data-sequence]:visible')
    const rowFor = (sequence: number) => diagnostics.locator(`.stream-row[data-sequence="${sequence}"]`)
    const runRow = diagnostics.locator('button[data-run="run-interaction-cinder"]')
    // Run 默认折叠：事件流与 Run 标识都按需展开。
    await expect(runRow).toHaveAttribute('aria-expanded', 'false')
    await expect(rows).toHaveCount(0)
    await expect(diagnostics.getByText('run-interaction-cinder', { exact: true })).toBeHidden()
    await expect(diagnostics.getByText(routeIds.cinder, { exact: true })).toBeHidden()
    await runRow.click()
    await expect(runRow).toHaveAttribute('aria-expanded', 'true')
    await expect(diagnostics.getByText('run-interaction-cinder', { exact: true })).toBeHidden()
    await inspector.getByRole('radio', { name: 'Professional' }).click()
    await expect(diagnostics.getByText('run-interaction-cinder', { exact: true })).toBeVisible()
    await expect(diagnostics.getByText(routeIds.cinder, { exact: true })).toBeVisible()
    await inspector.getByRole('radio', { name: 'Simple' }).click()
    // 展开内部过渡步骤后，所有原始事件仍可单独查看。
    for (const group of await diagnostics.locator('button[data-group="transition"]').all()) await group.click()
    await expect(rows).toHaveCount(4)
    const processGroup = diagnostics.locator('button[data-group="process"]')
    await expect(processGroup).toHaveAccessibleName(/^2 process events/)
    await expect(diagnostics.locator('pre:visible')).toHaveCount(0)
    await expect(diagnostics.getByText('interaction-cinder', { exact: true })).toBeVisible()
    for (const value of ['run-interaction-atlas', 'interaction-atlas', 'uninterpreted payload']) {
      await expect(diagnostics.getByText(value, { exact: true })).toBeHidden()
    }
    for (const event of events) await expect(diagnostics.getByText(event.kind, { exact: true })).toBeHidden()

    await processGroup.focus()
    await page.keyboard.press('Enter')
    await expect(processGroup).toHaveAttribute('aria-expanded', 'true')
    await expect(rows).toHaveCount(6)
    await expect(rowFor(13)).toContainText(/inferred/i)

    // Inspect each record independently so an accidental shared disclosure
    // cannot expose other payloads.
    for (const event of events) {
      const row = rowFor(event.sequence)
      await row.focus()
      await page.keyboard.press('Enter')
      await expect(row).toHaveAttribute('aria-expanded', 'true')
      await expect(diagnostics.getByText(event.kind, { exact: true })).toBeVisible()
      const payload = diagnostics.locator('pre:visible')
      await expect(payload).toHaveCount(1)
      expect(JSON.parse(await payload.innerText())).toEqual(event.payload)
      await row.focus()
      await page.keyboard.press('Space')
      await expect(row).toHaveAttribute('aria-expanded', 'false')
      await expect(payload).toHaveCount(0)
    }

    await inspector.getByRole('tab', { name: 'Conversation', exact: true }).click()
    await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText('Cinder client-visible answer')
    await expect(inspector.getByRole('tab')).toHaveText(['Conversation', 'Diagnostics'])
    await diagnosticsTab.click()
    // 折叠状态跨页签切换保留；组可双向切换。
    await expect(processGroup).toHaveAttribute('aria-expanded', 'true')
    await expect(rows).toHaveCount(6)
    await processGroup.click()
    await expect(rows).toHaveCount(4)
    await processGroup.click()
    await expect(rows).toHaveCount(6)

    const liveEvent: ObservationEvent = {
      ...events[3],
      sequence: 15,
      occurred_at: startedAt + 299_400,
      payload: { new_record: 'live raw payload', prior_sequence: 14 },
    }
    fixture.emit(liveEvent, 'Cinder client-visible answer')
    await expect(rows).toHaveCount(7)
    await expect(diagnosticsTab).toHaveAttribute('aria-selected', 'true')
    await expect(diagnostics.locator('pre:visible')).toHaveCount(0)
    await rowFor(15).focus()
    await page.keyboard.press('Enter')
    expect(JSON.parse(await diagnostics.locator('pre:visible').innerText())).toEqual(liveEvent.payload)
  })

  test('describes an unsaved delivered-response history as an observation warning, not a request failure', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const diagnostics = inspector.getByRole('tabpanel', { name: 'Diagnostics', exact: true })
    await diagnostics.locator('button[data-run="run-interaction-cinder"]').click()
    const reason = 'settlement_generation_commit:database busy'
    fixture.emit({
      sequence: 15,
      occurred_at: startedAt + 299_400,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'observation_gap',
      payload: { reason },
    })

    await expect(
      diagnostics.getByText(
        'The response was delivered to the client, but part of its interaction history could not be saved.',
        { exact: true },
      ),
    ).toBeVisible()
    await expect(diagnostics.getByText(reason, { exact: true })).toBeVisible()
    await expect(diagnostics.getByText('Request failed', { exact: true })).toHaveCount(0)
  })

  test('folds consecutive response updates without losing events or hiding intervening failures', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    const emit = (sequence: number, kind: string, payload: unknown) =>
      fixture.emit({
        sequence,
        occurred_at: startedAt + 299_000 + sequence,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind,
        payload,
      })
    for (let sequence = 11; sequence <= 13; sequence++) {
      emit(sequence, 'client_visible_content', { text: `chunk-${sequence}` })
    }
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const diagnostics = inspector.getByRole('tabpanel', { name: 'Diagnostics', exact: true })
    await diagnostics.locator('button[data-run="run-interaction-cinder"]').click()
    const groups = diagnostics.locator('button[data-group="process"]')
    const group = groups.first()
    await expect(groups).toHaveCount(1)
    await expect(group).toHaveAccessibleName(/× 3/)
    await expect(group).toHaveAttribute('aria-expanded', 'false')
    const records = diagnostics
      .locator('li[data-group="process"]')
      .first()
      .locator('.stream-row[data-sequence]:visible')
    await expect(records).toHaveCount(0)
    await group.focus()
    await page.keyboard.press('Enter')
    await expect(records).toHaveCount(3)

    emit(14, 'client_visible_content', { text: 'chunk-14' })
    await expect(group).toHaveAccessibleName(/× 4/)
    await expect(group).toHaveAttribute('aria-expanded', 'true')
    await expect(records).toHaveCount(4)
    for (let index = 0; index < 4; index++) {
      await records.nth(index).click()
      expect(JSON.parse(await diagnostics.locator('pre:visible').innerText())).toEqual({ text: `chunk-${11 + index}` })
      await records.nth(index).click()
    }

    emit(15, 'run_finished', {
      status: 'completed',
      delivery: { status: 'delivery_failed', reason: 'client_disconnected' },
    })
    emit(16, 'client_visible_content', { text: 'after-failure-16' })
    emit(17, 'client_visible_content', { text: 'after-failure-17' })
    await expect(groups).toHaveCount(2)
    await expect(group).toHaveAccessibleName(/× 4/)
    await expect(groups.last()).toHaveAccessibleName(/× 2/)
    await expect(diagnostics.getByText('client_disconnected', { exact: true })).toBeVisible()
    await group.focus()
    await page.keyboard.press('Space')
    await expect(records).toHaveCount(0)
    await expect(diagnostics.locator('pre:visible')).toHaveCount(0)
    await expect(diagnostics.getByText('client_disconnected', { exact: true })).toBeVisible()
  })

  test('orders related model events and client output by time, then sequence, without crossing intervening events', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    const rows: Array<[string, number, Record<string, unknown>]> = [
      ['model_turn_started', 0, { model_turn_id: 'ordered-turn', model_display_name: 'Cinder' }],
      ['target_attempt_started', 0, { model_turn_id: 'ordered-turn', attempt_id: 'ordered-attempt' }],
      ['user_input_recorded', 5000, {}],
      ['client_visible_content', 6000, { text: 'first streamed output' }],
      [
        'model_thinking',
        6500,
        { model_turn_id: 'ordered-turn', attempt_id: 'ordered-attempt', text: 'ordered thought', complete: true },
      ],
      [
        'target_attempt_finished',
        7000,
        {
          model_turn_id: 'ordered-turn',
          attempt_id: 'ordered-attempt',
          status: 'completed',
          usage: { output_tokens: 214 },
        },
      ],
      ['model_turn_finished', 7000, { model_turn_id: 'ordered-turn', status: 'completed' }],
      ['client_visible_content', 6600, { text: 'output recorded before upstream completion' }],
    ]
    const events = rows.map(([kind, offset, payload], index): ObservationEvent => ({
      sequence: 11 + index,
      occurred_at: startedAt + 290_000 + offset,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind,
      payload,
    }))
    for (const event of events) fixture.emit(event)
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const diagnostics = inspector.getByRole('tabpanel', { name: 'Diagnostics', exact: true })
    await diagnostics.locator('button[data-run="run-interaction-cinder"]').click()
    // 连续内容记录合并，完成事件仍是独立边界；展开后保留时间与 sequence 顺序。
    const processGroup = diagnostics.locator('button[data-group="process"]')
    await expect(processGroup).toHaveAccessibleName(/^4 process events/)
    await processGroup.click()
    for (const group of await diagnostics.locator('button[data-group="transition"]').all()) await group.click()
    const observed: Array<{ kind: string; payload: unknown }> = []
    for (const row of await diagnostics.locator('.stream-row[data-sequence]:visible').all()) {
      await row.click()
      observed.push({
        kind: await diagnostics.locator('.event-kind:visible code').innerText(),
        payload: JSON.parse(await diagnostics.locator('pre:visible').innerText()),
      })
      await row.click()
    }
    const expected = events
      .toSorted((a, b) => a.occurred_at - b.occurred_at || a.sequence - b.sequence)
      .map(({ kind, payload }) => ({ kind, payload }))
    expect(observed.slice(2)).toEqual(expected)
  })

  test('keeps thought, text, tool and final text in received order after reload', async ({ page }) => {
    await installObservationFixture(page, false, false, true, (detail) => {
      const run = detail.runs[0]
      const rows: Array<[string, Record<string, unknown>]> = [
        ['model_thinking', { text: 'ordered reasoning', block_id: 'order-thought', first_received_at: startedAt + 1 }],
        [
          'client_visible_content',
          { text: 'Before ordered tool', block_id: 'order-before', first_received_at: startedAt + 2 },
        ],
        ['platform_tool_started', { tool_id: 'order-tool', name: 'Ordered search', input: {} }],
        ['platform_tool_finished', { tool_id: 'order-tool', status: 'completed', content: 'ordered result' }],
        [
          'client_visible_content',
          { text: 'After ordered tool', block_id: 'order-after', first_received_at: startedAt + 5 },
        ],
      ]
      run.events = rows.map(([kind, payload], index) => ({
        sequence: 20 + index,
        occurred_at: startedAt + index + 1,
        interaction_id: detail.interaction.id,
        run_id: run.id,
        rejection_id: null,
        kind,
        payload,
      }))
    })
    await page.goto('/logs?interaction=interaction-cinder')
    const answer = page.getByRole('log', { name: 'Conversation' }).getByRole('article', { name: 'Cinder', exact: true })
    const assertOrder = async () => {
      await expect(answer).toContainText('After ordered tool')
      const text = await answer.innerText()
      expect(text.indexOf('Thinking')).toBeLessThan(text.indexOf('Before ordered tool'))
      expect(text.indexOf('Before ordered tool')).toBeLessThan(text.indexOf('Ordered search'))
      expect(text.indexOf('Ordered search')).toBeLessThan(text.indexOf('After ordered tool'))
    }
    await assertOrder()
    await page.reload()
    await assertOrder()
  })

  test('keeps concurrent tool calls at their start positions with results inline live and after reload', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page, false, false, true, (detail) => {
      if (detail.interaction.id === 'interaction-cinder')
        detail.runs[0].events = detail.runs[0].events.filter((event) => event.sequence >= 20)
    })
    await installPersistentObservationStream(page)
    await page.goto('/logs?interaction=interaction-cinder')
    const rows: Array<[string, Record<string, unknown>]> = [
      ['platform_tool_started', { tool_id: 'a', name: 'Concurrent A', input: {} }],
      ['client_visible_content', { block_id: 'concurrent-text-1', text: 'between-first' }],
      ['platform_tool_started', { tool_id: 'b', name: 'Concurrent B', input: {} }],
      ['platform_tool_finished', { tool_id: 'b', status: 'completed', content: 'Finished B' }],
      ['client_visible_content', { block_id: 'concurrent-text-2', text: 'between-results' }],
      ['platform_tool_finished', { tool_id: 'a', status: 'completed', content: 'Finished A' }],
    ]
    for (const [index, [kind, payload]] of rows.entries()) {
      const event: ObservationEvent = {
        sequence: 20 + index,
        occurred_at: startedAt + 299_000,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind,
        payload: { ...payload, receive_order: index + 1, first_received_at: startedAt + 299_000 },
      }
      fixture.emit(event)
      await sendObservation(page, 'observation', event, event.sequence)
    }
    const conversation = page.getByRole('log', { name: 'Conversation' })
    const assertOrder = async () => {
      await expect(conversation.getByRole('button', { name: 'Tool call Concurrent A', exact: true })).toBeVisible()
      await expect(conversation.getByText('between-results', { exact: true })).toBeVisible()
      const text = await conversation.innerText()
      const ordered = ['Tool call Concurrent A', 'between-first', 'Tool call Concurrent B', 'between-results']
      for (let index = 1; index < ordered.length; index++)
        expect(text.indexOf(ordered[index - 1])).toBeLessThan(text.indexOf(ordered[index]))
      await expect(conversation.locator('[data-activity-kind="tool"]')).toHaveCount(2)
      await expect(conversation.locator('[data-activity-kind="tool"][aria-busy="true"]')).toHaveCount(0)
      await expect(conversation.getByRole('button', { name: /^(Tool|Client) result/ })).toHaveCount(0)
    }
    await assertOrder()
    await page.reload()
    await assertOrder()
    await conversation.getByRole('button', { name: 'Tool call Concurrent B', exact: true }).click()
    await expect(conversation.getByText('Finished B', { exact: true })).toBeVisible()
    await expect(conversation.getByText('Finished A', { exact: true })).toHaveCount(0)
  })

  test('groups only consecutive same-name client tools and shows attempt-local output speed', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    const rows: Array<[string, Record<string, unknown>]> = [
      ['target_attempt_finished', { attempt_id: 'other-attempt', status: 'completed', usage: { output_tokens: 9999 } }],
      [
        'target_attempt_finished',
        {
          attempt_id: 'current-attempt',
          status: 'completed',
          cost_basis: 'subscription',
          cost: { amount: '1.25', currency: { symbol: '$' } },
          billing_state: 'charged',
          billing: { amount: '2.50', currency: { symbol: '$' } },
          duration_ms: 18750,
          first_token_ms: 7650,
          usage: { output_tokens: 1110 },
        },
      ],
      ...Array.from({ length: 4 }, (_, index): [string, Record<string, unknown>] => [
        'client_tool_handoff',
        { name: 'Bash', tool_id: `bash-${index}` },
      ]),
      ['client_tool_handoff', { name: 'Read', tool_id: 'read-1' }],
      ['client_tool_handoff', { name: 'Bash', tool_id: 'bash-4' }],
      ['client_tool_handoff', { name: 'Bash', tool_id: 'bash-5' }],
    ]
    for (const [index, [kind, payload]] of rows.entries()) {
      fixture.emit({
        sequence: 11 + index,
        occurred_at: startedAt + 299_000 + index,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind,
        payload,
      })
    }
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const diagnostics = inspector.getByRole('tabpanel', { name: 'Diagnostics', exact: true })
    // This Run is still delivering, so its speed is unknown independently of finished attempts.
    const runRow = diagnostics.locator('button[data-run="run-interaction-cinder"]')
    await expect(runRow).not.toContainText('Token speed')
    await runRow.click()
    // Attempt-local output / full duration: 1110 / 18.75 = 59.2; first-token wait is not subtracted.
    const attempt = diagnostics.getByRole('button', { name: /59\.2 tok\/s/ })
    await expect(attempt).toHaveAccessibleName(/Equivalent usage cost\s*\$1\.25.*Charged to API key\s*\$2\.50/)
    await expect(attempt).not.toContainText('Attempt cost')
    const groups = diagnostics.locator('button[data-group="tools"]')
    await expect(groups).toHaveCount(2)
    await expect(groups.first()).toHaveAccessibleName(/^Bash × 4 · Sent to client/)
    await expect(groups.last()).toHaveAccessibleName(/^Bash × 2 · Sent to client/)
    await expect(diagnostics.getByText('Read', { exact: true })).toBeVisible()
    const records = diagnostics.locator('li[data-group="tools"]').first().locator('.stream-row[data-sequence]:visible')
    await expect(records).toHaveCount(0)
    await groups.first().focus()
    await page.keyboard.press('Enter')
    await expect(records).toHaveCount(4)
    for (let index = 0; index < 4; index++) {
      await records.nth(index).click()
      expect(JSON.parse(await diagnostics.locator('pre:visible').innerText())).toEqual({
        name: 'Bash',
        tool_id: `bash-${index}`,
      })
      await records.nth(index).click()
    }
  })

  test('paged client handoffs wait after HTTP end, close independently, and retain manual expansion through late returns', async ({
    page,
  }) => {
    let phase = 0
    const fixture = await installObservationFixture(page, false, false, false, (detail) => {
      if (detail.interaction.id !== 'interaction-cinder') return
      const owner = detail.runs[0]
      const ordinary = (sequence: number, kind: string, payload: unknown, runId = owner.id): ObservationEvent => ({
        sequence,
        kind,
        payload,
        run_id: runId,
        interaction_id: detail.interaction.id,
        rejection_id: null,
        occurred_at: startedAt + sequence,
      })
      owner.status = phase < 2 ? 'waiting_client' : 'superseded'
      owner.terminal_reason = phase < 2 ? null : 'superseded'
      owner.finished_at = startedAt + 3
      owner.delivery_completed_at = startedAt + 3
      owner.events = [
        ordinary(1, 'client_tool_handoff', { tool_id: 'a', name: 'Read A', input: { path: 'a.txt' } }),
        ordinary(2, 'client_tool_handoff', { tool_id: 'b', name: 'Read B', input: { path: 'b.txt' } }),
        ordinary(3, 'run_finished', { status: 'waiting_client' }),
        ...Array.from({ length: 450 }, (_, index) =>
          ordinary(index + 4, 'client_visible_content', {
            text: `History paragraph ${index}\n\n`,
            item: `text:${index}`,
          }),
        ),
        ordinary(454, 'platform_tool_started', { tool_id: 'search', name: 'Search', input: { query: 'fixture' } }),
      ]
      if (phase >= 1)
        owner.events.push(
          ordinary(455, 'platform_tool_finished', {
            tool_id: 'search',
            status: 'failed',
            content: 'platform failure evidence',
          }),
        )
      if (phase >= 2) owner.events.push(ordinary(457, 'run_state_changed', {}))
      const child = {
        ...owner,
        id: 'run-results',
        parent_run_id: owner.id,
        started_at: startedAt + 456,
        events: [] as ObservationEvent[],
      }
      if (phase >= 1)
        child.events.push(
          ordinary(
            456,
            'client_tool_result',
            { results: [{ tool_id: 'a', content: 'client error evidence', is_error: true }] },
            child.id,
          ),
        )
      if (phase >= 3)
        child.events.push(
          ordinary(
            458,
            'client_tool_result',
            { results: [{ tool_id: 'b', content: 'legitimate late evidence', is_error: false }] },
            child.id,
          ),
        )
      detail.runs.push(child)
    })
    await installPersistentObservationStream(page)
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    const activity = (name: string) =>
      conversation
        .locator('[data-activity-kind="tool"]')
        .filter({ has: page.getByRole('button', { name: `Tool call ${name}`, exact: true }) })
    const search = activity('Search')
    await expect(search).toHaveAttribute('aria-busy', 'true')
    await expect(search.getByRole('button')).toHaveAttribute('aria-expanded', 'false')
    // The handoff is on older event pages, but its owning Run projection is current.
    for (let pageIndex = 0; pageIndex < 2; pageIndex++) {
      const release = fixture.holdNextRead('interaction-cinder')
      const response = page.waitForResponse((response) => {
        const url = new URL(response.url())
        return url.pathname.endsWith('/interaction-cinder/events') && url.searchParams.has('before_sequence')
      })
      await conversation.evaluate((element) => {
        const loader = element.querySelector('[data-older-loader]')
        if (!loader) throw new Error('missing older-events loader')
        element.scrollTop += loader.getBoundingClientRect().top - element.getBoundingClientRect().top
      })
      await expect(conversation.getByRole('status', { name: 'Loading earlier events', exact: true })).toBeInViewport()
      // Bodies are windowed: the previous page's oldest paragraph is mounted only while the loader is next to it.
      if (pageIndex === 1) await expect(conversation.getByText('History paragraph 51', { exact: true })).toHaveCount(1)
      release()
      await response
    }
    await conversation.evaluate((element) => {
      element.scrollTop = 0
    })
    await expect(conversation.getByText('History paragraph 0', { exact: true })).toHaveCount(1)
    const a = activity('Read A')
    const b = activity('Read B')
    await expect(a).toHaveAttribute('aria-busy', 'true')
    await expect(b).toHaveAttribute('aria-busy', 'true')
    await expect(b).toHaveAttribute('data-activity-status', 'waiting')
    await b.getByRole('button').click()
    const advance = async (next: number, sequence: number) => {
      phase = next
      const notification: ObservationEvent = {
        sequence,
        kind: 'run_state_changed',
        payload: {},
        run_id: 'run-interaction-cinder',
        interaction_id: 'interaction-cinder',
        rejection_id: null,
        occurred_at: startedAt + sequence,
      }
      fixture.updateRun('interaction-cinder', {
        status: next < 2 ? 'waiting_client' : 'superseded',
        terminal_reason: next < 2 ? null : 'superseded',
      })
      fixture.emit(notification)
      await sendObservation(page, 'observation', notification, sequence)
    }
    await advance(1, 456)
    await expect(a).toHaveAttribute('aria-busy', 'false')
    await expect(a).toHaveAttribute('data-activity-status', 'error')
    await expect(a.getByTitle('Failed', { exact: true })).toBeVisible()
    await expect(b).toHaveAttribute('aria-busy', 'true')
    await expect(search).toHaveAttribute('aria-busy', 'false')
    await expect(search).toHaveAttribute('data-activity-status', 'error')
    await advance(2, 457)
    await expect(b).toHaveAttribute('aria-busy', 'false')
    await expect(b).toHaveAttribute('data-activity-status', 'missing-result')
    await expect(b.getByTitle('Waiting ended: continued by a later request', { exact: true })).toBeVisible()
    await expect(b.getByRole('button')).toHaveAttribute('aria-expanded', 'true')
    await advance(3, 458)
    await expect(b).toHaveAttribute('data-activity-status', 'returned')
    await expect(b.getByTitle('Waiting ended: continued by a later request', { exact: true })).toHaveCount(0)
    await expect(b).toHaveAttribute('aria-busy', 'false')
    await expect(b.getByRole('button')).toHaveAttribute('aria-expanded', 'true')
    await expect(b.getByText('legitimate late evidence', { exact: true })).toBeVisible()
    await expect(conversation.getByRole('button', { name: /^(Tool|Client) result/ })).toHaveCount(0)
    await page.reload()
    await expect(search).toHaveAttribute('aria-busy', 'false')
  })

  for (const [reason, label] of [
    ['client_disconnected', 'Waiting ended: client disconnected'],
    ['client_wait_expired', 'Waiting ended: idle wait expired'],
    ['process_restarted', 'Waiting ended: platform restarted'],
    ['user_interrupted', 'Waiting ended: interrupted'],
  ]) {
    test(`authoritative ${reason} ends client waiting without fabricating a tool result`, async ({ page }) => {
      const fixture = await installObservationFixture(page, false, false, false, (detail) => {
        if (detail.interaction.id !== 'interaction-cinder') return
        const owner = detail.runs[0]
        owner.events = [
          {
            sequence: 11,
            kind: 'client_tool_handoff',
            payload: { tool_id: 'pending', name: 'Pending', input: null },
            run_id: owner.id,
            interaction_id: detail.interaction.id,
            rejection_id: null,
            occurred_at: startedAt + 11,
          },
          ...owner.events.filter((event) => event.sequence > 11),
        ]
        if (owner.status === 'running') owner.status = 'waiting_client'
      })
      await installPersistentObservationStream(page)
      await page.goto('/logs?interaction=interaction-cinder')
      const activity = page.getByRole('log', { name: 'Conversation' }).locator('[data-activity-kind="tool"]')
      await expect(activity).toHaveAttribute('aria-busy', 'true')
      const event: ObservationEvent = {
        sequence: 12,
        kind: 'run_state_changed',
        payload: {},
        run_id: 'run-interaction-cinder',
        interaction_id: 'interaction-cinder',
        rejection_id: null,
        occurred_at: startedAt + 12,
      }
      fixture.updateRun('interaction-cinder', { status: 'interrupted', terminal_reason: reason })
      fixture.emit(event)
      await sendObservation(page, 'observation', event, 12)
      await expect(activity).toHaveAttribute('aria-busy', 'false')
      await expect(activity).toHaveAttribute('data-activity-status', 'missing-result')
      await expect(activity.getByTitle(label, { exact: true })).toBeVisible()
      await activity.getByRole('button').click()
      await expect(activity.getByText('Client result', { exact: true })).toHaveCount(0)
      await expect(activity.getByRole('button')).toHaveAttribute('aria-expanded', 'true')
    })
  }

  for (const captureDebug of [false, true]) {
    test(`expands ordinary thinking and tool details with Debug ${captureDebug ? 'on' : 'off'} without storing content`, async ({
      page,
    }) => {
      let completed = false
      const fixture = await installObservationFixture(page, false, captureDebug, false, (detail) => {
        if (detail.interaction.id !== 'interaction-cinder') return
        const parent = detail.runs[0]
        parent.status = 'waiting_client'
        parent.finished_at = startedAt + 299_005
        parent.events = [
          ...parent.events,
          {
            sequence: 11,
            occurred_at: startedAt + 299_003,
            interaction_id: detail.interaction.id,
            run_id: parent.id,
            rejection_id: null,
            kind: 'client_tool_handoff',
            payload: { tool_id: 'call-bash', name: 'Bash', input: { command: 'printf "tool-output-sentinel"' } },
          },
        ]
        const ordinary = (sequence: number, kind: string, payload: unknown, runId = parent.id): ObservationEvent => ({
          sequence,
          kind,
          payload,
          run_id: runId,
          interaction_id: detail.interaction.id,
          rejection_id: null,
          occurred_at: startedAt + 299_000 + sequence,
        })
        // The thinking item is persisted by fixture.emit; do not fabricate a second row at its sequence.
        if (completed)
          parent.events.push(
            ordinary(14, 'platform_tool_started', {
              model_turn_id: 'activity-turn',
              tool_id: 'call-search',
              name: 'Web search',
              input: { query: 'fixture' },
            }),
            ordinary(15, 'platform_tool_finished', {
              model_turn_id: 'activity-turn',
              tool_id: 'call-search',
              status: 'completed',
              content: { answer: 'platform-output-sentinel' },
            }),
          )
        if (!completed) {
          parent.status = 'running'
          parent.finished_at = null
          parent.events = parent.events.filter(
            (event) => event.kind !== 'client_tool_handoff' && event.kind !== 'model_thinking',
          )
          return
        }
        const childId = 'run-cinder-tool-return'
        detail.runs.push({
          ...parent,
          id: childId,
          parent_run_id: parent.id,
          model_display_name: 'Cinder',
          started_at: startedAt + 299_006,
          status: 'running',
          finished_at: null,
          delivery_completed_at: null,
          events: [
            ordinary(
              16,
              'client_tool_result',
              { results: [{ tool_id: 'call-bash', content: 'tool-output-sentinel\n', is_error: false }] },
              childId,
            ),
          ],
        })
      })
      await installPersistentObservationStream(page)
      await page.goto('/logs?interaction=interaction-cinder')
      await expect(page.getByRole('tab', { name: 'Debug records', exact: true })).toHaveCount(0)
      const conversation = page.getByRole('log', { name: 'Conversation' })
      const thinking = conversation.getByRole('button', { name: /^Thinking(?:…)?$/ })
      const tool = conversation.getByRole('button', { name: 'Tool call Bash', exact: true })
      await expect(conversation).toContainText('Cinder client-visible answer')
      const thought = {
        block_id: 'activity-thinking',
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        kind: 'model_thinking_delta',
        model_turn_id: 'activity-turn',
        attempt_id: 'activity-attempt',
        occurred_at: startedAt + 299_001,
        revision: 1,
        text: 'Inspect the environment. Then run the command.',
      }
      await sendObservation(page, 'live_content', thought)
      await expect(thinking).toHaveAttribute('aria-expanded', 'false')
      await expect(thinking).toHaveAccessibleName('Thinking…')
      await expect(tool).toHaveCount(0)
      await expect(
        conversation.getByText('Inspect the environment. Then run the command.', { exact: true }),
      ).toBeHidden()
      await thinking.press('Enter')
      await expect(thinking).toHaveAttribute('aria-expanded', 'true')
      await expect(
        conversation.getByText('Inspect the environment. Then run the command.', { exact: true }),
      ).toBeVisible()
      completed = true
      fixture.emit({
        sequence: 17,
        occurred_at: startedAt + 299_008,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'model_thinking',
        payload: {
          model_turn_id: 'activity-turn',
          attempt_id: 'activity-attempt',
          block_id: thought.block_id,
          text: thought.text,
          complete: true,
        },
      })
      await sendObservation(
        page,
        'observation',
        {
          sequence: 17,
          occurred_at: startedAt + 299_008,
          interaction_id: thought.interaction_id,
          run_id: thought.run_id,
          rejection_id: null,
          kind: 'model_thinking',
          payload: {
            model_turn_id: thought.model_turn_id,
            attempt_id: thought.attempt_id,
            block_id: thought.block_id,
            text: thought.text,
            complete: true,
          },
        },
        17,
      )
      await expect(thinking).toHaveAccessibleName('Thinking')
      await expect(thinking).toHaveAttribute('aria-expanded', 'true')
      await expect(tool).toHaveAttribute('aria-expanded', 'false')
      await expect(conversation.getByRole('article', { name: 'Cinder', exact: true })).toHaveCount(1)
      const responseTime = conversation.getByRole('article', { name: 'Cinder', exact: true }).locator('time')
      await expect(responseTime).toHaveCount(1)
      await expect(responseTime).toHaveAttribute('datetime', new Date(startedAt + 299_006).toISOString())
      await tool.press('Enter')
      await expect(conversation.getByRole('heading', { name: 'Tool input', exact: true })).toBeVisible()
      await expect(conversation.getByText('Client result', { exact: true })).toBeVisible()
      await expect(conversation.getByText(/printf/)).toBeVisible()
      await expect(conversation.getByText('tool-output-sentinel', { exact: true })).toBeVisible()
      const platform = conversation.getByRole('button', { name: 'Tool call Web search', exact: true })
      await expect(platform).toHaveAttribute('aria-expanded', 'false')
      await platform.press('Enter')
      await expect(conversation.getByText('Tool result', { exact: true })).toBeVisible()
      await expect(conversation.getByText(/platform-output-sentinel/)).toBeVisible()
      await thinking.click()
      await expect(thinking).toHaveAttribute('aria-expanded', 'false')
      await page.reload()
      await expect(thinking).toHaveAttribute('aria-expanded', 'false')
      await expect(tool).toHaveAttribute('aria-expanded', 'true')
      await expect(conversation.getByText('Client result', { exact: true })).toBeVisible()
      expect(await page.evaluate(() => JSON.stringify({ ...localStorage }))).not.toContain('tool-output-sentinel')
    })
  }

  test('renders multiple thinking Markdown paragraphs live and after reload', async ({ page }) => {
    const fixture = await installObservationFixture(page, false, false, true)
    await installPersistentObservationStream(page)
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    const thinking = conversation.getByRole('button', { name: /^Thinking(?:…)?$/ })
    const scope = { model_turn_id: 'paragraph-turn', attempt_id: 'paragraph-attempt' }
    const emit = (sequence: number, kind: string, payload: unknown) =>
      fixture.emit({
        sequence,
        occurred_at: startedAt + 299_000 + sequence,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind,
        payload,
      })
    await expect(conversation).toBeVisible()
    const live = {
      ...scope,
      block_id: 'paragraph-thinking',
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      kind: 'model_thinking_delta',
      occurred_at: startedAt + 299_011,
      revision: 1,
      text: '**Selecting top ',
    }
    await sendObservation(page, 'live_content', live)
    await thinking.click()
    await sendObservation(page, 'live_content', {
      ...live,
      revision: 2,
      text: '**Selecting top five candidate features**',
    })
    const text = '**Selecting top five candidate features**\n\n**Implementing temp path and timestamp retrieval**'
    await sendObservation(page, 'live_content', { ...live, revision: 3, text })
    const content = conversation.locator('.markdown-content').filter({ hasText: 'Selecting top' })
    const assertParagraphs = async () => {
      await expect(content.locator('p')).toHaveCount(2)
      await expect(content.locator('strong')).toHaveText([
        'Selecting top five candidate features',
        'Implementing temp path and timestamp retrieval',
      ])
      await expect(content).not.toContainText('****')
    }
    await assertParagraphs()
    const payload = { ...scope, block_id: live.block_id, text, complete: true }
    emit(14, 'model_thinking', payload)
    await sendObservation(
      page,
      'observation',
      {
        sequence: 14,
        occurred_at: startedAt + 299_014,
        interaction_id: live.interaction_id,
        run_id: live.run_id,
        rejection_id: null,
        kind: 'model_thinking',
        payload,
      },
      14,
    )
    await expect(thinking).toHaveAccessibleName('Thinking')
    await page.reload()
    await expect(thinking).toHaveAttribute('aria-expanded', 'true')
    await assertParagraphs()
  })

  test('unselected canvas previews synchronize without a typing queue or body scope', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await installPersistentObservationStream(page)
    await page.emulateMedia({ reducedMotion: 'no-preference' })
    await page.goto('/logs')
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await page.clock.pauseAt(startedAt + 300_000)
    const text = ' Unselected current received tail 中文 e\u0301 👩🏽‍💻'.repeat(20)
    const event: ObservationEvent = {
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text,
        parts: [{ type: 'text', text }],
        item: 'text:unselected',
        block_id: 'block:unselected',
        complete: true,
      },
    }
    fixture.emit(event)
    const refreshed = page.waitForResponse((response) => response.url().endsWith('/observations/interactions/changes'))
    await sendObservation(page, 'observation', event, event.sequence)
    await page.clock.runFor(100)
    await refreshed
    // Clock remains paused after refresh: an accidental typing queue cannot finish here.
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText(text.trim())
    expect(
      await page.evaluate(
        () => (window as unknown as { observationLiveScopes: string[] }).observationLiveScopes.length,
      ),
    ).toBe(0)
  })

  test('switching and closing rejects old scoped bodies while current snapshots render immediately', async ({
    page,
  }) => {
    await installObservationFixture(page)
    await installPersistentObservationStream(page)
    await page.emulateMedia({ reducedMotion: 'no-preference' })
    await page.goto('/logs?interaction=interaction-cinder')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector).toBeVisible()
    const block = {
      block_id: 'switch-body',
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      kind: 'client_visible_content_delta',
      model_turn_id: 'turn',
      attempt_id: 'attempt',
      occurred_at: startedAt + 299_000,
      revision: 1,
      text: 'Only selected A',
    }
    await sendObservation(page, 'live_content', block)
    await expect(inspector.getByRole('log')).toContainText(block.text)
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await node(page, 'Boreal', 'waiting_client').click()
    await expect(inspector.getByRole('heading', { name: 'Boreal', exact: true, level: 2 })).toBeVisible()
    await page.clock.pauseAt(startedAt + 300_000)
    const current = {
      ...block,
      interaction_id: 'interaction-boreal',
      run_id: 'run-interaction-boreal',
      text: 'Current B snapshot 中文 👩🏽‍💻'.repeat(100),
    }
    await sendObservation(page, 'live_snapshot', { blocks: [current] })
    await expect(inspector.getByRole('log')).toContainText(current.text)
    await sendObservation(page, 'live_content', { ...block, revision: 2, text: 'Late A must not appear' })
    await expect(inspector.getByRole('log')).not.toContainText('Late A must not appear')
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await sendObservation(page, 'live_content', { ...current, revision: 2, text: 'Late closed B' })
    await expect(inspector).toHaveCount(0)
    expect(
      await page.evaluate(
        () => (window as unknown as { observationLiveScopes: string[] }).observationLiveScopes.length,
      ),
    ).toBe(2)
  })

  test('selected live output catches up within a fixed 300ms deadline without another subscription', async ({
    page,
  }) => {
    await installObservationFixture(page, false, false, true)
    await installPersistentObservationStream(page)
    await page.emulateMedia({ reducedMotion: 'no-preference' })
    const liveRequests = () =>
      page.evaluate(() => (window as unknown as { observationLiveScopes: string[] }).observationLiveScopes.length)
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    await expect(conversation).toBeVisible()
    await expect.poll(liveRequests).toBe(1)
    await expect(node(page, 'Cinder', 'running').locator('article')).toBeVisible()
    await page.clock.pauseAt(startedAt + 300_000)
    const block = {
      block_id: 'budget-output',
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      kind: 'client_visible_content_delta',
      model_turn_id: 'turn-budget',
      attempt_id: 'attempt-budget',
      occurred_at: startedAt + 299_000,
      item: 'text:budget',
      part_index: 0,
      revision: 1,
      text: 'First received',
    }
    await sendObservation(page, 'live_content', block)
    await expect(conversation).toContainText(block.text)
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText(block.text)
    // Each delta must overlap the card's 4096-unit tail. Replacing the entire tail
    // flushes it immediately, so the next delta would start a new reveal budget.
    const append = ' 中文 e\u0301 👩🏽‍💻'.repeat(150)
    const revealStartedAt = await page.evaluate(() => performance.now())
    await sendObservation(page, 'live_content', { ...block, revision: 2, text: block.text + append })
    await page.clock.runFor(150)
    const latest = block.text + append + append + ' latest received tail'
    await conversation.evaluate(
      (log, { latest, startedAt }) => {
        const proof = { startedAt, visibleAt: null as number | null }
        const observer = new MutationObserver(() => {
          if (
            Array.from(log.querySelectorAll('.markdown-content')).some(
              (element) => element.textContent?.trim() === latest.trim(),
            )
          ) {
            proof.visibleAt = performance.now()
            observer.disconnect()
          }
        })
        observer.observe(log, { childList: true, subtree: true, characterData: true })
        ;(window as unknown as { observationRevealProof: typeof proof }).observationRevealProof = proof
      },
      { latest, startedAt: revealStartedAt },
    )
    await sendObservation(page, 'live_content', { ...block, revision: 3, text: latest })
    await page.clock.runFor(150)
    await expect(conversation.locator('.markdown-content').filter({ hasText: 'First received' })).toHaveText(latest)
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('latest received tail')
    const proof = await page.evaluate(
      () =>
        (window as unknown as { observationRevealProof: { startedAt: number; visibleAt: number | null } })
          .observationRevealProof,
    )
    expect(proof.visibleAt).not.toBeNull()
    const revealWait = proof.visibleAt! - proof.startedAt
    expect(revealWait).toBeLessThanOrEqual(300)
    console.log(`controlled_animation_visible_ms=${revealWait}`)
    test.info().annotations.push({ type: 'controlled_animation_visible_ms', description: `${revealWait}` })
    expect(await liveRequests()).toBe(1)
    const thought = {
      ...block,
      block_id: 'budget-thinking',
      kind: 'model_thinking_delta',
      text: 'Thinking seed',
      revision: 1,
    }
    await sendObservation(page, 'live_content', thought)
    await conversation.getByRole('button', { name: 'Thinking…', exact: true }).click()
    await expect(conversation).toContainText(thought.text)
    const thinkingTail = thought.text + ' 思考 e\u0301 👩🏽‍💻'.repeat(400)
    await sendObservation(page, 'live_content', { ...thought, revision: 2, text: thinkingTail })
    await page.clock.runFor(300)
    await expect(conversation.locator('.markdown-content').filter({ hasText: 'Thinking seed' })).toHaveText(
      thinkingTail,
    )
    const longSeed = 'Older tail 中文 e\u0301 👩🏽‍💻 '.repeat(400) + 'SLIDING-SEED'
    await sendObservation(page, 'live_snapshot', { blocks: [{ ...block, revision: 4, text: longSeed }] })
    const cardPreview = node(page, 'Cinder', 'running').locator('.tail-preview .markdown-content')
    await expect(cardPreview).toContainText('SLIDING-SEED')
    const slidingAppend = ' SLIDING-APPEND '.repeat(80) + 'SLIDING-END'
    await sendObservation(page, 'live_content', { ...block, revision: 5, text: longSeed + slidingAppend })
    await page.clock.runFor(100)
    expect(await cardPreview.innerText()).not.toContain('SLIDING-END')
    await page.clock.runFor(200)
    await expect(cardPreview).toContainText('SLIDING-END')
    expect(await liveRequests()).toBe(1)
    const restored = 'Reconnect snapshot 中文 👩🏽‍💻'
    await sendObservation(page, 'live_snapshot', { blocks: [{ ...block, revision: 6, text: restored }] })
    await expect(conversation.locator('.markdown-content').filter({ hasText: 'Reconnect snapshot' })).toHaveText(
      restored,
    )
    const terminal = restored + ' received terminal tail'.repeat(500)
    await sendObservation(page, 'live_content', { ...block, revision: 7, text: terminal })
    await sendObservation(page, 'live_finished', { interaction_id: block.interaction_id, run_id: block.run_id })
    await expect(conversation.locator('.markdown-content').filter({ hasText: 'Reconnect snapshot' })).toHaveText(
      terminal,
    )
    expect(await liveRequests()).toBe(1)
  })

  test('reveals only received live graphemes and respects paused reading and reduced motion', async ({ page }) => {
    const fixture = await installObservationFixture(page, false, false, true)
    await installPersistentObservationStream(page)
    await page.emulateMedia({ reducedMotion: 'no-preference' })
    await page.goto('/logs')
    await node(page, 'Cinder', 'running').getByRole('heading', { name: 'Cinder', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector).toBeVisible()
    const conversation = inspector.getByRole('log', { name: 'Conversation' })
    const responseActor = conversation.getByRole('article', { name: 'Cinder', exact: true })
    const response = responseActor.locator('.markdown-content')
    const initial = 'Seed '
    await expect(response).toBeHidden()
    const delta = `New live text: ${'🙂 e\u0301 👩🏽‍💻 '.repeat(8)}Finished.`
    const firstEvent: ObservationEvent = {
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: delta,
        parts: [{ type: 'text', text: delta }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    }
    const live = {
      block_id: 'grapheme-output',
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      kind: 'client_visible_content_delta',
      model_turn_id: 'turn',
      attempt_id: 'attempt',
      occurred_at: firstEvent.occurred_at,
      item: 'text:grapheme',
      part_index: 0,
      revision: 1,
      text: initial,
    }
    await sendObservation(page, 'live_content', live)
    await expect(response).toHaveText(initial.trim())
    // 等已收到的首段挂载后再暂停帧时钟，避免冻结详情挂载本身。
    await page.clock.pauseAt(startedAt + 300_000)
    await responseActor.evaluate((element) => {
      const samples: string[] = []
      Object.assign(window, { conversationSamples: samples })
      new MutationObserver(() =>
        samples.push(element.querySelector('.markdown-content')?.textContent?.trim() ?? ''),
      ).observe(element, { childList: true, subtree: true, characterData: true })
    })
    await sendObservation(page, 'live_content', { ...live, revision: 2, text: initial + delta })
    await page.clock.runFor(100)
    await expect(response).toBeVisible()
    expect(await response.innerText()).not.toBe(initial + delta)
    await page.clock.runFor(400)
    await expect(response).toHaveText(initial + delta)
    const samples = await page.evaluate(
      () => (window as unknown as { conversationSamples: string[] }).conversationSamples,
    )
    const prefixes = new Set(['', initial.trim()])
    let prefix = initial
    for (const { segment } of new Intl.Segmenter(undefined, { granularity: 'grapheme' }).segment(delta)) {
      prefix += segment
      prefixes.add(prefix.trim())
    }
    expect(samples.some((sample) => sample.length > initial.length && sample.length < prefix.length)).toBe(true)
    expect(samples.every((sample) => prefixes.has(sample))).toBe(true)

    await page.emulateMedia({ reducedMotion: 'reduce' })
    await conversation.evaluate((element) => {
      element.scrollTop = 0
      element.dispatchEvent(new Event('scroll'))
      ;(window as unknown as { conversationSamples: string[] }).conversationSamples.length = 0
    })
    const secondDelta = ' Additional received content.'.repeat(30)
    await sendObservation(page, 'live_content', { ...live, revision: 3, text: initial + delta + secondDelta })
    await expect(response).toHaveText(initial + delta + secondDelta)
    expect(await conversation.evaluate((element) => element.scrollTop)).toBe(0)
    const reducedSamples = await page.evaluate(
      () => (window as unknown as { conversationSamples: string[] }).conversationSamples,
    )
    expect(reducedSamples).toContain(initial + delta + secondDelta)
    expect(
      reducedSamples.every((sample) => sample === initial + delta || sample === initial + delta + secondDelta),
    ).toBe(true)
    await inspector.getByRole('button', { name: 'New activity · Back to latest', exact: true }).click()
    await expect
      .poll(() => conversation.evaluate((element) => element.scrollHeight - element.clientHeight - element.scrollTop))
      .toBeLessThanOrEqual(2)
    await inspector.getByRole('tab', { name: 'Diagnostics', exact: true }).click()
    const finishedEvent: ObservationEvent = {
      sequence: 13,
      occurred_at: startedAt + 299_200,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'run_finished',
      payload: { status: 'completed', delivery: { delivered: true } },
    }
    firstEvent.payload = {
      ...(firstEvent.payload as object),
      text: initial + delta + secondDelta,
      parts: [{ type: 'text', text: initial + delta + secondDelta }],
      block_id: live.block_id,
      item: live.item,
    }
    fixture.emit(firstEvent)
    fixture.emit(finishedEvent)
    await sendObservation(page, 'live_finished', { interaction_id: live.interaction_id, run_id: live.run_id })
    await sendObservation(page, 'observation', finishedEvent, finishedEvent.sequence)
    await expect(
      inspector
        .getByRole('tabpanel', { name: 'Diagnostics', exact: true })
        .getByText('Completed', { exact: true })
        .first(),
    ).toBeVisible()
    await expect(inspector.getByRole('tab', { name: 'Diagnostics', exact: true })).toHaveAttribute(
      'aria-selected',
      'true',
    )
    await inspector.getByRole('tab', { name: 'Conversation', exact: true }).click()
    await expect(response).toHaveText(initial + delta + secondDelta)
  })

  test('renders streamed GFM tables in conversation and output previews without overflowing a narrow viewport', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page, false, false, true)
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await page.goto('/logs?interaction=interaction-cinder')
    const conversation = page.getByRole('log', { name: 'Conversation' })
    const response = conversation.getByRole('article', { name: 'Cinder', exact: true })
    const chunks = [
      '## 核心配置\n\n| 项目 | 详情 |\n',
      '| --- | --- |\n',
      '| 处理器 | **AMD 锐龙 9 8940HX** |\n| 内存 | 48GB DDR5 |\n',
    ]
    for (const [index, text] of chunks.entries()) {
      fixture.emit({
        sequence: 11 + index,
        occurred_at: startedAt + 299_000 + index,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'client_visible_content',
        payload: { text },
      })
      if (index === 0) await expect(response.getByRole('heading', { name: '核心配置' })).toBeVisible()
      if (index === 1) await expect(response.getByRole('columnheader')).toHaveText(['项目', '详情'])
    }
    await expect(response.getByRole('cell')).toHaveText(['处理器', 'AMD 锐龙 9 8940HX', '内存', '48GB DDR5'])
    await expect(response.locator('td strong')).toHaveText('AMD 锐龙 9 8940HX')
    await page.setViewportSize({ width: 320, height: 850 })
    await expect(response.getByRole('table')).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320)
    await page.setViewportSize({ width: 1280, height: 900 })
    await page.getByRole('button', { name: 'Close', exact: true }).click()
    const preview = node(page, 'Cinder', 'running').getByRole('button', { name: 'Model output', exact: true })
    await preview.focus()
    const tooltip = page.getByRole('tooltip')
    await expect(tooltip.getByRole('columnheader')).toHaveText(['项目', '详情'])
    await expect(tooltip.getByRole('cell')).toHaveText(['处理器', 'AMD 锐龙 9 8940HX', '内存', '48GB DDR5'])
  })

  test('shares formula and diagram rendering with expanded thinking while retaining invalid source', async ({
    page,
  }) => {
    const source =
      'Inline $x^2$ and $\\sqrt{x}$\n\n$$\\frac{1}{2}$$\n\n\\(y+1\\)\n\n\\[z=2\\]\n\n```mermaid\nflowchart LR\nStart --> Middle --> Finish\n```\n\n$\\invalidmacro{x}$\n\n```mermaid\ninvalid diagram\n```'
    await installObservationFixture(page, false, false, false, (detail) => {
      if (detail.interaction.id !== 'interaction-atlas') return
      const run = detail.runs[0]
      const visible = run.events.find((event) => event.kind === 'client_visible_content')!
      // Detail and event-page reads share the recorded events array. Replace it
      // instead of appending thinking again on every read and reload.
      run.events = [
        ...run.events.map((event) =>
          event === visible
            ? { ...event, payload: { text: source, block_id: 'shared-markdown', complete: true } }
            : event,
        ),
        { ...visible, sequence: 11, kind: 'model_thinking', payload: { text: source, block_id: 'shared-thinking' } },
      ]
    })
    await installPersistentObservationStream(page)
    await page.goto('/logs?interaction=interaction-atlas')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    const conversation = inspector.getByRole('log', { name: 'Conversation' })
    const answer = conversation.getByRole('article', { name: 'Atlas', exact: true })
    await expect(answer.getByRole('math')).toHaveCount(5)
    await expect(answer.locator('.katex svg')).toBeVisible()
    expect(
      await answer
        .locator('.katex svg')
        .evaluate((svg) => svg.getBoundingClientRect().height / Number.parseFloat(getComputedStyle(svg).fontSize)),
    ).toBeGreaterThan(0.5)
    await expect(answer.locator('svg:visible').filter({ hasText: 'Finish' })).toBeVisible()
    expect(
      await answer
        .locator('svg')
        .filter({ hasText: 'Finish' })
        .evaluate((element) => {
          const svg = element as SVGSVGElement
          const content = svg.getBBox()
          const box = svg.viewBox.baseVal
          return (
            content.x >= box.x &&
            content.y >= box.y &&
            content.x + content.width <= box.x + box.width &&
            content.y + content.height <= box.y + box.height
          )
        }),
    ).toBe(true)
    const thought = answer.getByRole('button', { name: 'Thinking', exact: true })
    await expect(thought).toHaveAttribute('aria-expanded', 'false')
    await thought.click()
    await expect(answer.getByRole('math')).toHaveCount(10)
    await expect(answer.locator('svg:visible').filter({ hasText: 'Finish' })).toHaveCount(2)
    await expect(answer).toContainText('\\invalidmacro{x}')
    await expect(answer.locator('.markdown-render-error')).toHaveCount(4)
    await page.reload()
    await expect(inspector.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    await expect(thought).toHaveAttribute('aria-expanded', 'true')
    await expect(answer.getByRole('math')).toHaveCount(10)
    await expect(answer.locator('.katex svg')).toHaveCount(2)
    await expect(answer.locator('svg:visible').filter({ hasText: 'Finish' })).toHaveCount(2)
    await expect(answer.locator('code').filter({ hasText: '\\invalidmacro{x}' })).toHaveCount(2)
    await expect(answer.locator('code').filter({ hasText: 'invalid diagram' })).toHaveCount(2)
    await expect(answer.locator('.markdown-render-error')).toHaveCount(4)
  })

  test('previews only configured Artifact image grants without exposing Artifact URIs', async ({ page }) => {
    const artifact = `stravia://artifacts/${'a'.repeat(55)}`
    const validToken = '1'.repeat(64)
    const expiredToken = '2'.repeat(64)
    const downloads: string[] = []
    let externalRequests = 0
    const image = Buffer.from(
      'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=',
      'base64',
    )
    const server = createServer((request, response) => {
      const token = request.url?.split('/').at(-1) ?? ''
      downloads.push(token)
      if (token === validToken) {
        response.writeHead(200, {
          'content-type': 'image/png',
          'content-disposition': 'attachment; filename="generated.png"',
        })
        response.end(image)
      } else {
        response.writeHead(410).end()
      }
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    try {
      const origin = `http://127.0.0.1:${(server.address() as { port: number }).port}`
      await installObservationFixture(page, false, false, false, (detail) => {
        if (detail.interaction.id !== 'interaction-atlas') return
        const text = [
          `![Generated portrait](${origin}/client/v1/artifacts/downloads/${validToken} "${artifact}")`,
          `![Expired portrait](${origin}/client/v1/artifacts/downloads/${expiredToken} "${artifact}")`,
          `![External tracker](https://untrusted.invalid/v1/artifacts/downloads/${validToken})`,
        ].join('\n\n')
        detail.runs[0].events = detail.runs[0].events.map((event) =>
          event.kind === 'client_visible_content'
            ? { ...event, payload: { text, block_id: 'artifact-images', complete: true } }
            : event,
        )
      })
      await page.route('**/api/v1/settings/artifact_settings', (route) =>
        route.fulfill({
          json: {
            data: settingResponse(route, {
              client_base_url: `${origin}/client`,
              external_signed_downloads: false,
              file_public_base_url: null,
              s3: null,
            }),
          },
        }),
      )
      await page.route('https://untrusted.invalid/**', (route) => {
        externalRequests++
        return route.abort()
      })
      await installPersistentObservationStream(page)
      await page.goto('/logs?interaction=interaction-atlas')
      const conversation = page.getByRole('log', { name: 'Conversation' })
      const portrait = conversation.getByRole('img', { name: 'Generated portrait', exact: true })
      await expect(portrait).toBeVisible()
      await expect
        .poll(() => portrait.evaluate((image) => (image instanceof HTMLImageElement ? image.naturalWidth : 0)))
        .toBe(1)
      await conversation.getByText('Open image', { exact: true }).click()
      const viewer = page.getByRole('dialog', { name: 'Open image', exact: true })
      await expect(viewer).toBeVisible()
      await expect(viewer.getByRole('img', { name: 'Generated portrait', exact: true })).toBeVisible()
      await expect(viewer).not.toContainText('stravia://')
      await expect(viewer).not.toContainText(artifact)
      const downloadPromise = page.waitForEvent('download')
      await viewer.getByRole('link', { name: 'Download image', exact: true }).click()
      const download = await downloadPromise
      await download.path()
      expect(download.suggestedFilename()).toBe('generated.png')
      await expect(viewer).toBeVisible()
      await page.keyboard.press('Escape')
      await expect(viewer).toHaveCount(0)
      await expect(conversation.getByRole('button', { name: 'Open image', exact: true })).toBeFocused()
      await expect(conversation.getByRole('link', { name: 'Download image', exact: true })).toHaveCount(1)
      await expect(conversation).toContainText('Image unavailable')
      await expect(conversation).not.toContainText('stravia://')
      await expect(conversation).not.toContainText(artifact)
      await expect(conversation.getByRole('img', { name: 'External tracker', exact: true })).toHaveCount(0)
      expect(externalRequests).toBe(0)
      expect(downloads.filter((token) => token === expiredToken)).toHaveLength(1)
      await page.reload()
      await expect(portrait).toBeVisible()
      await expect(conversation).toContainText('Image unavailable')
      await expect(conversation).not.toContainText('stravia://')
      await expect(conversation).not.toContainText(artifact)
      await conversation.getByRole('button', { name: 'Open image', exact: true }).click()
      await expect(viewer).toBeVisible()
      await expect(viewer).not.toContainText('stravia://')
      await expect(viewer).not.toContainText(artifact)
      await page.keyboard.press('Escape')
      await expect(viewer).toHaveCount(0)
      expect(externalRequests).toBe(0)
    } finally {
      server.closeAllConnections()
      if (server.listening)
        await new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())))
    }
  })

  test('renders safe Markdown and keeps the newest output line inside the card', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    const card = node(page, 'Cinder', 'running').locator('article')
    await expect(card).toBeVisible()

    for (const sequence of [11, 12]) {
      const tail = [
        '# Answer',
        ...Array.from({ length: 12 }, (_, index) => `Paragraph ${index}: **bold** and \`code\`.`),
        '<img src="https://example.invalid/tracker" onerror="window.markdownExecuted=true">',
        '<script>window.markdownExecuted=true</script>',
        '[unsafe](javascript:alert(1))',
        `**Latest ${sequence}** with \`code\``,
      ].join('\n\n')
      fixture.emit(
        {
          sequence,
          occurred_at: startedAt + 299_000 + sequence,
          interaction_id: 'interaction-cinder',
          run_id: 'run-interaction-cinder',
          rejection_id: null,
          kind: 'client_visible_content',
          payload: {
            text: tail,
            parts: [{ type: 'text', text: tail }],
            item: 'text:0',
            block_id: 'block:0',
            complete: true,
          },
        },
        tail,
      )
      const latest = card.locator('.tail-preview .markdown-content strong').filter({ hasText: `Latest ${sequence}` })
      await expect(latest).toBeVisible()
      await expect
        .poll(async () =>
          latest.evaluate((element) => {
            const line = element.getBoundingClientRect()
            const viewport = element.closest('.tail-preview')!.getBoundingClientRect()
            return line.top >= viewport.top && line.bottom <= viewport.bottom + 1
          }),
        )
        .toBe(true)
      await expect(card.locator('.tail-preview .markdown-content code').last()).toHaveText('code')
      await expect(card.locator('img, script, [onerror], a[href^="javascript:"]')).toHaveCount(0)
      expect(await page.evaluate(() => 'markdownExecuted' in window)).toBe(false)
    }
  })

  test('selection invalidates a pending preview without losing the mounted card or accepting late text', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    await installPersistentObservationStream(page)
    const outputId = contentOf('Cinder client-visible answer').refs[0].content_id
    const held = await holdNextContents(page, outputId)
    await page.goto('/logs')
    const card = node(page, 'Cinder', 'running').getByRole('button', { name: 'Model output' })
    try {
      const request = await held.pending
      fixture.rewriteContent('Cinder client-visible answer', 'Fresh Cinder answer')
      await node(page, 'Atlas', 'completed').press('Enter')
      await expect(card).toContainText('Fresh Cinder answer')
      const late = page.waitForResponse((response) => response.request() === request)
      held.release()
      await (await late).finished()
      await expect(card).toContainText('Fresh Cinder answer')
      await expect(card).not.toContainText('Cinder client-visible answer')
    } finally {
      held.release()
    }
  })

  test('disconnect restarts a pending tooltip without retrying a failed preview', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await installPersistentObservationStream(page)
    fixture.failContents(true)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    const input = node(page, 'Atlas', 'completed').getByRole('button', { name: 'User input' })
    const failure = 'Could not load this text. Request failed'
    await expect(input).toContainText(failure)
    const held = await holdNextContents(page)
    try {
      await input.hover()
      await held.pending
      fixture.failContents(false)
      fixture.rewriteContent('Atlas user question', 'Fresh Atlas question')
      await page.evaluate(() => window.dispatchEvent(new CustomEvent('observation-fixture', { detail: 'disconnect' })))
      const tooltip = page.getByRole('tooltip')
      await expect(tooltip.locator('strong')).toHaveText('Fresh Atlas question')
      await expect(input).toContainText(failure)
      await tooltip.getByRole('button', { name: 'Retry' }).click()
      await expect(input.locator('strong')).toHaveText('Fresh Atlas question')
    } finally {
      held.release()
    }
  })

  test('pending project A previews never read through B while its forest is pending', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await installPersistentObservationStream(page)
    const items = [
      { id: 'alpha', name: 'Alpha' },
      { id: 'beta', name: 'Beta' },
    ]
    await page.route('**/api/v1/projects', (route) => route.fulfill({ json: { data: { items, total: items.length } } }))
    const beta = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    await page.route('**/api/v1/observations/interactions?**', async (route) => {
      if (new URL(route.request().url()).searchParams.get('project_id') === 'beta') {
        beta.resolve()
        await release.promise
      }
      await route.fallback()
    })
    const betaReads: string[] = []
    await page.route('**/api/v1/observations/contents?**', async (route) => {
      const url = new URL(route.request().url())
      if (url.searchParams.get('project_id') !== 'beta') return route.fallback()
      betaReads.push(url.searchParams.get('ids')!)
      await route.fulfill({ json: { data: { contents: [] } } })
    })
    const held = await holdNextContents(page, contentOf('Cinder client-visible answer').refs[0].content_id)
    const selectProject = async (name: string) => {
      await page.getByRole('button', { name: /^Filters(?: · \d+)?$/ }).click()
      await page.getByLabel('Project', { exact: true }).click()
      await page.getByRole('option', { name, exact: true }).click()
      await page.getByRole('button', { name: 'Apply filters' }).click()
    }
    await page.goto('/logs?project_id=alpha')
    const card = node(page, 'Cinder', 'running').getByRole('button', { name: 'Model output' })
    try {
      const request = await held.pending
      expect(new URL(request.url()).searchParams.get('project_id')).toBe('alpha')
      await selectProject('Beta')
      await beta.promise
      await expect(card).toHaveCount(0)
      fixture.rewriteContent('Cinder client-visible answer', 'Fresh Alpha answer')
      await selectProject('Alpha')
      await expect(card).toContainText('Fresh Alpha answer')
      expect(betaReads).toEqual([])
    } finally {
      held.release()
      release.resolve()
    }
  })

  test('authentication refresh clears rendered previews before replaying the content read', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await installPersistentObservationStream(page)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    const input = node(page, 'Atlas', 'completed').getByRole('button', { name: 'User input', exact: true })
    await expect(input.locator('strong')).toHaveText('Atlas user question')
    const refresh = Promise.withResolvers<void>()
    await page.route(
      '**/api/v1/auth/state',
      async (route) => {
        await refresh.promise
        await route.fulfill({ json: { data: { authenticated: true } } })
      },
      { times: 1 },
    )
    // 刷新会卸载整个旧森林。先完成触发读取的指针动作，再允许 401 返回。
    const unauthorized = Promise.withResolvers<void>()
    await page.route(
      '**/api/v1/observations/contents?**',
      async (route) => {
        await unauthorized.promise
        await route.fulfill({ status: 401 })
      },
      { times: 1 },
    )
    fixture.rewriteContent('Atlas user question', 'Atlas refreshed')
    await input.hover()
    unauthorized.resolve()
    try {
      await expect(input).toHaveCount(0)
      await expect(page.getByText('Atlas user question', { exact: true })).toHaveCount(0)
    } finally {
      refresh.resolve()
    }
    await expect(input.locator('strong')).toHaveText('Atlas refreshed')
  })

  test('revalidates content with If-None-Match and shows re-masked text after the credential mapping changes', async ({
    page,
  }) => {
    const fixture = await installObservationFixture(page)
    await installPersistentObservationStream(page)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    const input = node(page, 'Atlas', 'completed').getByRole('button', { name: 'User input', exact: true })
    const tooltip = page.getByRole('tooltip')
    await expect(input.locator('strong')).toHaveText('Atlas user question')
    // 指针仍在卡片上时再次 hover 不会产生新的指针事件，每次读取前先移开。
    const openTooltip = async (text: string) => {
      await page.mouse.move(0, 0)
      await input.hover()
      await expect(tooltip.locator('strong')).toHaveText(text)
      const request = fixture.contentRequests.at(-1)!
      await page.keyboard.press('Escape')
      await page.mouse.move(0, 0)
      await expect(tooltip).toBeHidden()
      return request
    }

    const first = await openTooltip('Atlas user question')
    expect(first.status).toBe(200)
    // 同一请求键再次读取：带上服务端签发的验证器，正文未变时答复 304。
    const second = await openTooltip('Atlas user question')
    expect(second).toMatchObject({ ids: first.ids, ifNoneMatch: first.etag, status: 304 })

    // 凭据映射变化后服务端重新遮蔽：ETag 改变，客户端展示新文本而不是缓存的旧文本。
    fixture.rewriteContent('Atlas user question', 'Atlas masked question')
    const third = await openTooltip('Atlas masked question')
    expect(third).toMatchObject({ ids: first.ids, ifNoneMatch: first.etag, status: 200 })
    expect(third.etag).not.toBe(first.etag)

    // 断开再连接后，旧会话的验证器和正文都不能复用。
    await page.evaluate(() => window.dispatchEvent(new CustomEvent('observation-fixture', { detail: 'disconnect' })))
    await expect
      .poll(() =>
        page.evaluate(
          () =>
            'observationEventScopes' in window &&
            Array.isArray(window.observationEventScopes) &&
            window.observationEventScopes.length,
        ),
      )
      .toBe(2)
    const fresh = await openTooltip('Atlas masked question')
    expect(fresh).toMatchObject({ ids: first.ids, ifNoneMatch: null, status: 200 })
  })

  test('a failed content read is styled as an error with its reason and Retry recovers it', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    fixture.failContents(true)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    const input = node(page, 'Atlas', 'completed').getByRole('button', { name: 'User input', exact: true })
    await expect(input).toContainText('Could not load this text. Request failed')
    await expect(input).not.toContainText('content store offline')
    // 失败不用弱化色承载：文字色是 destructive 语义色，而不是 muted-foreground。
    const colors = await input.evaluate((button) => {
      const resolve = (token: string) => {
        const probe = document.createElement('span')
        probe.style.color = `var(${token})`
        button.append(probe)
        const color = getComputedStyle(probe).color
        probe.remove()
        return color
      }
      const text = Array.from(button.querySelectorAll('span')).find((element) =>
        element.textContent?.startsWith('Could not load'),
      )
      return {
        shown: text ? getComputedStyle(text).color : null,
        destructive: resolve('--destructive'),
        muted: resolve('--muted-foreground'),
      }
    })
    expect(colors.shown).toBe(colors.destructive)
    expect(colors.shown).not.toBe(colors.muted)

    await input.hover()
    const tooltip = page.getByRole('tooltip')
    await expect(tooltip).toContainText('Could not load this text. Request failed')
    await expect(tooltip).not.toContainText('content store offline')
    fixture.failContents(false)
    await tooltip.getByRole('button', { name: 'Retry', exact: true }).click()
    await expect(input.locator('strong')).toHaveText('Atlas user question')
    // 成功后重新打开：全文可读，不再出现 Retry。
    await page.keyboard.press('Escape')
    await page.mouse.move(0, 0)
    await expect(tooltip).toBeHidden()
    await input.hover()
    await expect(tooltip.locator('strong')).toHaveText('Atlas user question')
    await expect(tooltip.getByRole('button', { name: 'Retry', exact: true })).toHaveCount(0)
  })

  test('input and recent output previews expand without opening details and remain readable outside the scaled canvas', async ({
    page,
  }) => {
    await installObservationFixture(page)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    const card = node(page, 'Atlas', 'completed')
    const input = card.getByRole('button', { name: 'User input', exact: true })
    const output = card.getByRole('button', { name: 'Model output', exact: true })
    await expect(input.locator('strong')).toHaveText('Atlas user question')
    await expect(output).toContainText('Atlas client-visible answer')
    await expect(input).not.toContainText('Atlas client-visible answer')
    await expect(
      node(page, 'Boreal', 'waiting_client').getByRole('button', { name: 'User input', exact: true }),
    ).toContainText('No text input recorded.')
    await input.hover()
    const tooltip = page.getByRole('tooltip')
    await expect(tooltip).toBeVisible()
    await expect(tooltip.locator('code')).toHaveText('Markdown')
    await tooltip.hover()
    await expect(tooltip).toBeVisible()
    expect(await tooltip.evaluate((element) => element.closest('.svelte-flow__viewport') === null)).toBe(true)
    const scrollRegion = tooltip.getByRole('region')
    await scrollRegion.evaluate((element) => {
      element.scrollTop = element.scrollHeight
    })
    await expect(tooltip.getByText('Input preview ending', { exact: true })).toBeInViewport()
    await page.keyboard.press('Escape')
    await expect(tooltip).toBeHidden()
    await output.focus()
    await expect(tooltip).toContainText('Atlas client-visible answer')
    await output.press('Enter')
    await expect(tooltip).toBeVisible()
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toBeHidden()
    await page.keyboard.press('Escape')
    await expect(tooltip).toBeHidden()
    await input.focus()
    await input.press('ArrowDown')
    await expect(tooltip.getByRole('region')).toBeFocused()
    await tooltip.getByRole('region').press('End')
    await expect(tooltip.getByText('Input preview ending', { exact: true })).toBeInViewport()
    await page.keyboard.press('Escape')
    await expect(tooltip).toBeHidden()
    await page.getByRole('button', { name: 'Enter fullscreen', exact: true }).click()
    await input.hover()
    await expect(tooltip).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(tooltip).toBeHidden()
    await expect(page.getByRole('button', { name: 'Exit fullscreen', exact: true })).toBeVisible()
    await page.getByRole('button', { name: 'Exit fullscreen', exact: true }).click()
    await card.getByRole('heading', { name: 'Atlas', exact: true }).click()
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toBeVisible()
  })

  test('dragging on a card preview pans the canvas without opening tooltip or inspector', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    // 分开验证平移本身与分页重排，两次都不能把拖拽当成悬停。
    const fixture = await installObservationFixture(page, true)
    await page.goto('/logs')
    const card = node(page, 'Cinder', 'running')
    const output = card.getByRole('button', { name: 'Model output', exact: true })
    await expect(output).toBeVisible()
    const box = (await output.boundingBox())!
    const before = await viewportTransform(page)

    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2)
    await page.mouse.down()
    await page.mouse.move(box.x + box.width / 2 + 180, box.y + box.height / 2, { steps: 8 })
    await page.mouse.up()

    const after = await viewportTransform(page)
    expect(Math.abs(after.x - before.x)).toBeGreaterThan(120)
    expect((await output.boundingBox())!.x - box.x).toBeGreaterThan(120)
    await expect(page.getByRole('tooltip')).toBeHidden()
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toBeHidden()

    await page.clock.pauseAt(startedAt + 300_000)
    const loading = page.getByText('Loading more…', { exact: true })
    await expect(loading).toBeVisible()
    fixture.releaseRemainingRoots()
    await expect(loading).toBeHidden()
    // Appending another shelf must keep the original preview anchored under the pointer.
    const nextPreview = output
    await expect
      .poll(async () => {
        await page.clock.runFor(16)
        return nextPreview.evaluateAll((elements) => elements.some((element) => element.matches(':hover')))
      })
      .toBe(true)
    await page.clock.runFor(500)
    await expect(page.getByRole('tooltip')).toBeHidden()
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toBeHidden()

    // 不移出再移入：同一预览内主动移动也应恢复悬停。
    await page.mouse.move(box.x + box.width / 2 + 184, box.y + box.height / 2)
    await page.clock.runFor(500)
    await expect(page.getByRole('tooltip')).toContainText('Cinder client-visible answer')
  })

  test('a credential discovery link opens its exact observation outside the loaded root batch', async ({ page }) => {
    await installObservationFixture(page, true)
    await page.goto('/logs?interaction=interaction-ember')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('heading', { name: 'Ember', exact: true, level: 2 })).toBeVisible()
    await expect(inspector.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toHaveCount(0)
    await page.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(inspector).toBeHidden()
  })

  test.describe('credential hit highlight', () => {
    const hitEvent = (
      sequence: number,
      kind: 'credential_mappings_created' | 'credential_mappings_reused',
      discoveries: unknown[],
    ): ObservationEvent => ({
      sequence,
      occurred_at: startedAt + sequence,
      interaction_id: 'interaction-atlas',
      run_id: 'run-interaction-atlas',
      rejection_id: null,
      kind,
      payload: { discoveries },
    })
    const located = (...locators: Array<Record<string, unknown>>) => ({
      rule_ids: [...new Set(locators.map((locator) => locator.rule_id))],
      source_types: [...new Set(locators.map((locator) => locator.source_type))],
      locators,
    })
    const toolEvents = (): ObservationEvent[] =>
      (
        [
          ['platform_tool_started', { tool_id: 'call-a', name: 'Deploy', input: { query: 'hit-tool-input' } }],
          ['platform_tool_finished', { tool_id: 'call-a', status: 'completed', content: 'hit-tool-result' }],
          ['platform_tool_started', { tool_id: 'call-b', name: 'Lookup', input: { query: 'hit-lookup-input' } }],
          ['platform_tool_finished', { tool_id: 'call-b', status: 'completed', content: 'hit-lookup-result' }],
        ] as const
      ).map(([kind, payload], index) => ({
        sequence: 30 + index,
        occurred_at: startedAt + 30 + index,
        interaction_id: 'interaction-atlas',
        run_id: 'run-interaction-atlas',
        rejection_id: null,
        kind,
        payload,
      }))
    const withHits =
      (events: ObservationEvent[]) =>
      (detail: InteractionDetail): void => {
        if (detail.interaction.id === 'interaction-atlas') detail.runs[0].events = events
      }
    const ruleCatalog = async (page: Page): Promise<void> => {
      await page.route('**/api/v1/reversible-redaction/rules', (route) =>
        route.fulfill({
          json: {
            data: {
              rules: [
                {
                  id: 'github-pat',
                  name: 'GitHub token',
                  description: '',
                  enabled: true,
                  target: 'token',
                  regex: null,
                  path: null,
                  secret_group: 0,
                  keywords: [],
                  filter: '',
                  components: [],
                  skip_report: false,
                  specificity: 1,
                  confidence: 'high',
                },
                {
                  id: 'aws-key',
                  name: 'AWS key',
                  description: '',
                  enabled: true,
                  target: 'token',
                  regex: null,
                  path: null,
                  secret_group: 0,
                  keywords: [],
                  filter: '',
                  components: [],
                  skip_report: false,
                  specificity: 1,
                  confidence: 'high',
                },
              ],
              prefilter: '',
              filter: '',
            },
          },
        }),
      )
      await page.route('**/api/v1/reversible-redaction/custom-rules', (route) => route.fulfill({ json: { data: [] } }))
    }
    const mixedHits = [
      hitEvent(20, 'credential_mappings_created', [
        located(
          { rule_id: 'github-pat', source_type: 'user_message', latest_input: true },
          { rule_id: 'github-pat', source_type: 'tool_arguments', tool_id: 'call-a' },
        ),
      ]),
      hitEvent(21, 'credential_mappings_reused', [
        located(
          { rule_id: 'aws-key', source_type: 'tool_result', tool_id: 'call-b' },
          { rule_id: 'aws-key', source_type: 'system_or_history' },
          { rule_id: 'github-pat', source_type: 'tool_arguments', tool_id: 'earlier-interaction-call' },
        ),
      ]),
      ...toolEvents(),
    ]

    test('marks new and reused blocks, opens the hit tool for the session and keeps the saved preference', async ({
      page,
    }) => {
      await ruleCatalog(page)
      const fixture = await installObservationFixture(page, false, false, true, withHits(mixedHits))
      await page.goto('/logs?interaction=interaction-atlas&highlight=credential-hits')
      const inspector = page.getByRole('complementary', { name: 'Observation details' })
      const banner = inspector.getByRole('status').filter({ hasText: 'credential hits' })
      await expect(banner).toContainText('5 credential hits (2 new / 3 reused)')
      await expect(banner).toContainText('2 came from earlier history or have no retained text.')

      const conversation = inspector.getByRole('log', { name: 'Conversation' })
      await expect(conversation.locator('[data-credential-hit="created"]')).toHaveCount(2)
      await expect(conversation.locator('[data-credential-hit="reused"]')).toHaveCount(1)
      await expect(conversation.getByRole('button', { name: 'New: GitHub token', exact: true })).toHaveCount(2)
      await expect(conversation.getByRole('button', { name: 'Reused: AWS key', exact: true })).toHaveCount(1)
      // The user message holds the first new hit, so the reading position lands there rather than at the latest content.
      await expect(conversation.locator('[data-credential-hit="created"]').first()).toBeInViewport()
      await expect(conversation.locator('[data-credential-hit="created"]').first()).toContainText('Atlas user question')

      // Hit tool blocks open without being asked and without touching the saved expansion preference.
      await expect(conversation.getByText('hit-tool-input')).toBeVisible()
      await expect(conversation.getByText('hit-tool-result')).toBeVisible()
      await expect(conversation.getByText('hit-lookup-result')).toBeVisible()
      expect(
        await page.evaluate(() =>
          Object.keys(localStorage).filter((key) => key.startsWith('stravia:observation-activity:')),
        ),
      ).toEqual([])

      const detailRequests = fixture.detailRequests.length
      await banner.getByRole('button', { name: 'Clear highlight' }).click()
      await expect(conversation.locator('[data-credential-hit]')).toHaveCount(0)
      await expect(banner).toHaveCount(0)
      await expect.poll(() => new URL(page.url()).search).toBe('?interaction=interaction-atlas')
      expect(fixture.detailRequests).toHaveLength(detailRequests)
      await expect(inspector).toBeVisible()
    })

    test('shows a tool call hit and its result hit on the same block', async ({ page }) => {
      await ruleCatalog(page)
      const events = [
        hitEvent(20, 'credential_mappings_created', [
          located({ rule_id: 'github-pat', source_type: 'tool_arguments', tool_id: 'call-a' }),
        ]),
        hitEvent(21, 'credential_mappings_reused', [
          located({ rule_id: 'aws-key', source_type: 'tool_result', tool_id: 'call-a' }),
        ]),
        ...toolEvents().slice(0, 2),
      ]
      await installObservationFixture(page, false, false, true, withHits(events))
      await page.goto('/logs?interaction=interaction-atlas&highlight=credential-hits')
      const conversation = page
        .getByRole('complementary', { name: 'Observation details' })
        .getByRole('log', { name: 'Conversation' })
      const block = conversation.locator('[data-credential-hit]')
      await expect(block).toHaveCount(1)
      await expect(block).toHaveAttribute('data-credential-hit', 'created')
      await expect(block.getByRole('button', { name: 'New: GitHub token', exact: true })).toBeVisible()
      await expect(block.getByRole('button', { name: 'Reused: AWS key', exact: true })).toBeVisible()
      await expect(block.getByText('hit-tool-input')).toBeVisible()
      await expect(block.getByText('hit-tool-result')).toBeVisible()
    })

    test('sends hits without a block to their run in diagnostics', async ({ page }) => {
      await ruleCatalog(page)
      await installObservationFixture(page, false, false, true, withHits(mixedHits))
      await page.goto('/logs?interaction=interaction-atlas&highlight=credential-hits')
      const inspector = page.getByRole('complementary', { name: 'Observation details' })
      await inspector.getByRole('button', { name: 'Show in diagnostics' }).click()
      await expect(inspector.getByRole('tab', { name: 'Diagnostics' })).toHaveAttribute('aria-selected', 'true')
      await expect(inspector.locator('#obs-run-run-interaction-atlas')).toBeInViewport()
    })

    test('loads earlier events until the new hit appears', async ({ page }) => {
      await ruleCatalog(page)
      const filler: ObservationEvent[] = Array.from({ length: 250 }, (_, index) => ({
        sequence: 100 + index,
        occurred_at: startedAt + 100 + index,
        interaction_id: 'interaction-atlas',
        run_id: 'run-interaction-atlas',
        rejection_id: null,
        kind: 'checkpoint',
        payload: { stage: `stage-${index}` },
      }))
      const events = [
        hitEvent(20, 'credential_mappings_created', [
          located({ rule_id: 'github-pat', source_type: 'user_message', latest_input: true }),
        ]),
        ...filler,
        hitEvent(400, 'credential_mappings_reused', [
          located({ rule_id: 'aws-key', source_type: 'system_or_history' }),
        ]),
      ]
      const fixture = await installObservationFixture(page, false, false, true, withHits(events))
      await page.goto('/logs?interaction=interaction-atlas&highlight=credential-hits')
      const inspector = page.getByRole('complementary', { name: 'Observation details' })
      await expect(inspector.getByRole('status').filter({ hasText: 'credential hits' })).toContainText(
        '2 credential hits (1 new / 1 reused)',
      )
      await expect(inspector.locator('[data-credential-hit="created"]')).toHaveCount(1)
      expect(fixture.eventRequests.some((url) => url.searchParams.has('before_sequence'))).toBe(true)
    })

    test('says so for records that predate locators and highlights nothing', async ({ page }) => {
      await ruleCatalog(page)
      const legacy = hitEvent(20, 'credential_mappings_created', [
        { rule_ids: ['github-pat'], source_types: ['user_message'] },
      ])
      await installObservationFixture(page, false, false, true, withHits([legacy]))
      await page.goto('/logs?interaction=interaction-atlas&highlight=credential-hits')
      const inspector = page.getByRole('complementary', { name: 'Observation details' })
      await expect(
        inspector.getByRole('status').filter({ hasText: 'No credential hit in this request can be located' }),
      ).toBeVisible()
      await expect(inspector.locator('[data-credential-hit]')).toHaveCount(0)
    })

    test('leaves ordinary browsing untouched even when events carry locators', async ({ page }) => {
      await installObservationFixture(page, false, false, true, withHits(mixedHits))
      await page.goto('/logs?interaction=interaction-atlas')
      const inspector = page.getByRole('complementary', { name: 'Observation details' })
      await expect(inspector.getByRole('log', { name: 'Conversation' })).toContainText('Atlas user question')
      await expect(inspector.locator('[data-credential-hit]')).toHaveCount(0)
      await expect(inspector.getByRole('status').filter({ hasText: 'credential hits' })).toHaveCount(0)
    })

    test('drops the highlight together with the inspector', async ({ page }) => {
      await ruleCatalog(page)
      await installObservationFixture(page, false, false, true, withHits(mixedHits))
      await page.goto('/logs?interaction=interaction-atlas&highlight=credential-hits')
      const inspector = page.getByRole('complementary', { name: 'Observation details' })
      await expect(inspector.locator('[data-credential-hit]')).toHaveCount(3)
      await inspector.getByRole('button', { name: 'Close', exact: true }).click()
      await expect(inspector).toHaveCount(0)
      await expect.poll(() => new URL(page.url()).searchParams.has('highlight')).toBe(false)
    })

    test('drops the highlight when another interaction is selected', async ({ page }) => {
      await ruleCatalog(page)
      await installObservationFixture(page, false, false, true, withHits(mixedHits))
      await page.goto('/logs?interaction=interaction-atlas&highlight=credential-hits')
      const inspector = page.getByRole('complementary', { name: 'Observation details' })
      await expect(inspector.locator('[data-credential-hit]')).toHaveCount(3)
      await node(page, 'Cinder', 'running').press('Enter')
      await expect(inspector.getByRole('heading', { name: 'Cinder', exact: true, level: 2 })).toBeVisible()
      await expect(inspector.locator('[data-credential-hit]')).toHaveCount(0)
      expect(new URL(page.url()).searchParams.has('highlight')).toBe(false)
    })
  })

  test('diagnostic ticket issuance is single flight and closing the selection cancels navigation', async ({ page }) => {
    await installObservationFixture(page)
    let issued = 0
    let downloads = 0
    const gate = Promise.withResolvers<void>()
    await page.route('**/api/v1/observations/interactions/interaction-atlas/debug-bundle-tickets', async (route) => {
      issued++
      await gate.promise
      await route.fulfill({
        json: {
          data: {
            download_url: `/api/v1/observations/debug-bundles/${'a'.repeat(64)}`,
            expires_at: Date.now() + 60_000,
            through_sequence: 10,
          },
        },
      })
    })
    await page.route('**/api/v1/observations/debug-bundles/*', async (route) => {
      downloads++
      await route.fulfill({ status: 404 })
    })
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    await node(page, 'Atlas', 'completed').getByRole('heading', { name: 'Atlas', exact: true }).click()
    const response = page.waitForResponse((r) => r.url().endsWith('/interaction-atlas/debug-bundle-tickets'))
    try {
      await page.getByRole('button', { name: 'Debug bundle', exact: true }).dblclick()
      await page.getByRole('button', { name: 'Close', exact: true }).click()
      await node(page, 'Boreal', 'waiting_client').press('Enter')
      await expect(
        page
          .getByRole('complementary', { name: 'Observation details' })
          .getByRole('heading', { name: 'Boreal', level: 2 }),
      ).toBeVisible()
    } finally {
      gate.resolve()
    }
    await (await response).finished()
    await page.getByRole('button', { name: 'Close', exact: true }).click()
    expect(issued).toBe(1)
    expect(downloads).toBe(0)
  })

  test('downloads the bundle as a file without entering the application router', async ({ page }) => {
    await installObservationFixture(page)
    await page.route('**/api/v1/observations/interactions/interaction-atlas/debug-bundle-tickets', (route) =>
      route.fulfill({
        json: {
          data: {
            download_url: `/api/v1/observations/debug-bundles/${'a'.repeat(64)}`,
            expires_at: Date.now() + 60_000,
            through_sequence: 10,
          },
        },
      }),
    )
    const emptyZip = Buffer.alloc(22)
    emptyZip.writeUInt32LE(0x06054b50)
    await page.route(`**/api/v1/observations/debug-bundles/${'a'.repeat(64)}`, (route) =>
      route.fulfill({
        contentType: 'application/zip',
        headers: { 'content-disposition': 'attachment; filename="observation.zip"', 'cache-control': 'no-store' },
        body: emptyZip,
      }),
    )
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    await node(page, 'Atlas', 'completed').getByRole('heading', { name: 'Atlas', exact: true }).click()
    const download = page.waitForEvent('download')
    const ticketRequest = page.waitForRequest((request) =>
      request.url().endsWith('/interaction-atlas/debug-bundle-tickets'),
    )
    await page.getByRole('button', { name: 'Debug bundle', exact: true }).click()
    expect((await ticketRequest).postDataJSON()).toEqual({})
    const completed = await download
    expect(completed.suggestedFilename()).toBe('observation.zip')
    expect(await completed.failure()).toBeNull()
    await expect(page).toHaveURL('/admin/logs')
  })

  test('canvas ignores shortcuts inside menus and resolves a jump during collapse', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await installObservationFixture(page, false, false, false, undefined, startedAt, [longCanvas()])
    await page.goto('/logs')
    await expect(page.locator('[data-id="turn-30"] .preview-trigger').first()).toBeVisible()
    await page.getByRole('button', { name: 'More actions' }).click()
    const menu = page.getByRole('menu')
    await expect(menu).toBeVisible()
    const before = await viewportTransform(page)
    await menu.press('[')
    expect(await viewportTransform(page)).toEqual(before)
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: 'Expand all', exact: true }).click()
    await expect(page.locator('.turn-rail button')).toHaveCount(30)
    // 同一任务内先提交收起请求，再点击仍在屏幕上的旧轨道，worker 此时尚不能回传布局。
    await page.evaluate(async () => {
      document.querySelector<HTMLButtonElement>('.spine-controls button')!.click()
      await Promise.resolve()
      document.querySelector<HTMLButtonElement>('.turn-rail button[title^="Code 6 ·"]')!.click()
    })
    const target = page.locator('[data-id="turn-6"]')
    await expect(target.locator('article')).toHaveClass(/node-selected/)
    await expect(target).toBeInViewport()
  })

  test('overview preserves live output on demand and fits historical failure content', async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await installObservationFixture(page, false, false, false, undefined, startedAt, [longCanvas()])
    await installPersistentObservationStream(page)
    await page.goto('/logs?interaction=turn-30')
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector).toBeVisible()
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    await expect(page.locator('.observation-canvas')).toHaveAttribute('data-zoom-tier', 'overview')
    const block = {
      block_id: 'zoom',
      interaction_id: 'turn-30',
      run_id: 'run-turn-30',
      kind: 'client_visible_content_delta',
      model_turn_id: 'turn',
      attempt_id: 'attempt',
      occurred_at: startedAt + 299000,
      revision: 1,
      text: 'Live until committed',
    }
    await sendObservation(page, 'live_content', block)
    await expect(inspector.getByRole('log')).toContainText(block.text)
    await page.locator('[data-id="turn-30"]').getByRole('button', { name: 'Model output' }).click()
    await expect(page.getByRole('tooltip')).toContainText(block.text)
    const issue = page.locator('[data-id="turn-19"] article')
    await expect(issue.locator('.historical-failure-label')).toBeVisible()
    expect(
      await issue.evaluate((card) => {
        const duration = card.querySelector<HTMLElement>('.duration')!
        return (
          duration.offsetTop + duration.offsetHeight + parseFloat(getComputedStyle(card).paddingBottom) <=
          card.offsetHeight
        )
      }),
    ).toBe(true)
  })

  test('summary remains stable as SSE adds the thirteenth interaction', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    for (const n of [11, 12])
      fixture.addInteraction(
        interaction(`item-${n}`, `root-${n}`, null, `More ${n}`, routeIds.atlas, 'completed', 240000 + n),
      )
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    const atlas = node(page, 'Atlas', 'completed')
    await expect(atlas.locator('article')).toHaveAttribute('data-zoom-tier', 'summary')
    const input = atlas.getByRole('button', { name: 'User input' })
    await expect(input).toContainText('Atlas user question')
    emitNova(fixture)
    await expect(page.getByRole('button', { name: '3 active' })).toBeVisible()
    await expect(atlas.locator('article')).toHaveAttribute('data-zoom-tier', 'summary')
    await expect(input).toContainText('Atlas user question')
  })

  test('long canvas folds branches, expands through rail and keyboard, and unloads distant previews', async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.emulateMedia({ reducedMotion: 'reduce', colorScheme: 'light' })
    const fixture = await installObservationFixture(page, false, false, false, undefined, startedAt, [longCanvas()])
    await page.goto('/logs')
    const canvas = page.locator('.observation-canvas')
    const card = (n: number) => page.locator(`.svelte-flow__node[data-id="turn-${n}"]`)
    const rail = page.locator('.turn-rail')
    await expect(card(30).locator('.preview-trigger').first()).toBeVisible()
    await expect(card(29)).toBeInViewport()
    expect((await viewportTransform(page)).zoom).toBeGreaterThanOrEqual(0.72)
    const fit = page.getByRole('button', { name: 'Load and show all chains' })
    await fit.click()
    await expect(canvas).toHaveAttribute('data-zoom-tier', 'overview')
    await expect(canvas.locator('.preview-trigger')).toHaveCount(0)
    await expect(canvas.locator('.capsule')).toHaveCount(4)
    await expect(canvas.locator('.capsule').first()).toContainText('T2–T11')
    const reads = fixture.contentRequests.length
    await page.getByRole('button', { name: 'Expand all', exact: true }).click()
    await expect(rail.locator('button')).toHaveCount(30)
    await expect(canvas.locator('.capsule')).toHaveCount(0)
    await expect(card(19)).toBeInViewport()
    expect(fixture.contentRequests.length).toBe(reads)
    await page.getByRole('button', { name: 'Collapse chains' }).click()
    await expect(rail.locator('.grouped')).toHaveCount(4)
    await rail.locator('.grouped').first().click()
    await expect(card(2).locator('article')).toHaveClass(/node-selected/)
    await expect(card(2)).toBeInViewport()
    await page.keyboard.press(']')
    await expect(card(3).locator('article')).toHaveClass(/node-selected/)
    await page.keyboard.press('[')
    await expect(card(2).locator('article')).toHaveClass(/node-selected/)
    await page.keyboard.press('e')
    await expect(card(19).locator('article')).toHaveClass(/node-selected/)
    await page.keyboard.press('f')
    await expect(card(23).locator('article')).toHaveClass(/node-selected/)
    await page.keyboard.press('Shift+F')
    await expect(card(12).locator('article')).toHaveClass(/node-selected/)
    await page.keyboard.press('0')
    await expect(card(30)).toBeInViewport()
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toHaveCount(0)
  })

  test('long canvas collapses one selected group or all directly from partial expansion', async ({ page }) => {
    await page.setViewportSize({ width: 1600, height: 1100 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await installObservationFixture(page, false, false, false, undefined, startedAt, [longCanvas()])
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    const controls = page.locator('.spine-controls button')
    const capsule = page.locator('.capsule').filter({ hasText: 'T2–T11' })
    const groups = page.locator('.turn-rail .grouped')
    const local = page.getByRole('button', { name: 'Collapse T2–T11' })
    const details = page.getByRole('complementary', { name: 'Observation details' })
    const collapse = page.getByRole('button', { name: 'Collapse chains' })
    await expect(controls).toHaveText(['Expand all'])
    await expect(groups).toHaveCount(4)
    await expect(local).toHaveCount(0)
    for (const action of [local, collapse]) {
      await capsule.click()
      await expect(controls).toHaveText(['Expand all', 'Collapse chains'])
      await expect(groups).toHaveCount(3)
      await expect(local).toBeInViewport()
      const first = page.locator('[data-id="turn-2"]')
      const before = (await first.boundingBox())!
      await page.locator(action === local ? '[data-id="turn-2"] .turn' : '[data-id="turn-3"] .turn').click()
      await expect(details).toBeVisible()
      await action.click()
      await expect(details).toHaveCount(0)
      await expect(groups).toHaveCount(4)
      await expect(capsule).toBeInViewport()
      if (action === local) {
        const after = (await capsule.boundingBox())!
        expect(Math.abs(after.y + after.height / 2 - before.y - before.height / 2)).toBeLessThan(1)
      }
      await expect(controls).toHaveText(['Expand all'])
    }
    await controls.click()
    await expect(controls).toHaveText(['Collapse chains'])
    await expect(groups).toHaveCount(0)
    await expect(local).toHaveCount(0)
    await collapse.click()
    await expect(groups).toHaveCount(4)
    await expect(controls).toHaveText(['Expand all'])
  })

  for (const width of [1440, 390]) {
    test(`active control has one clickable frame and isolates keyboard navigation at ${width}px`, async ({ page }) => {
      await page.setViewportSize({ width, height: width === 390 ? 844 : 900 })
      await installObservationFixture(page)
      await page.goto('/logs')
      const toggle = page.getByRole('button', { name: '2 active', exact: true })
      const panel = page.locator('.canvas-progress')
      const items = page.locator('.active-list button')
      await expect(toggle).toBeVisible()
      await expect(panel).toHaveCSS('border-top-width', '0px')
      await expect(toggle).toHaveCSS('border-top-width', '1px')
      const box = (await toggle.boundingBox())!
      expect((await panel.boundingBox())!.width).toBeCloseTo(box.width, 0)
      await page.mouse.click(box.x + box.width - 2, box.y + box.height / 2)
      await expect(items).toHaveCount(2)
      if (width === 390) {
        const list = page.locator('.active-list')
        const names = list.locator('.active-name > *')
        await expect(names).toHaveText(['Cinder', '#roota', 'Boreal', '#roota'])
        expect(await list.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
        expect(await names.evaluateAll((nodes) => nodes.every((el) => el.clientWidth >= el.scrollWidth))).toBe(true)
      }
      await page.mouse.click(box.x + box.width / 2, box.y + 2)
      await expect(items).toHaveCount(0)
      await toggle.press('ArrowDown')
      await expect(items.first()).toBeFocused()
      await page.keyboard.press('ArrowDown')
      await expect(items.last()).toBeFocused()
      await page.keyboard.press('ArrowUp')
      await expect(items.first()).toBeFocused()
      await page.keyboard.press('[')
      await expect(items.first()).toBeFocused()
      await page.keyboard.press('Escape')
      await expect(items).toHaveCount(0)
      await expect(toggle).toBeFocused()
      await expect(toggle).toHaveCSS('outline-style', 'solid')
      await toggle.click()
      await page.mouse.click(width / 2, 10)
      await expect(items).toHaveCount(0)
      await page.getByRole('button', { name: 'Enter fullscreen', exact: true }).click()
      await toggle.click()
      await expect(items).toHaveCount(2)
      await page.keyboard.press('Escape')
      await expect(toggle).toBeFocused()
      await expect(items).toHaveCount(0)
      await expect(page.getByRole('button', { name: 'Exit fullscreen', exact: true })).toBeVisible()
    })
  }

  test('long canvas tracks the viewport beyond the active shelf and respects selection and rail hover', async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1600, height: 1000 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const roots = Array.from({ length: 12 }, (_, i) => {
      const id = `short-${i}`
      const item = interaction(id, id, null, `Short ${i}`, routeIds.cinder, i < 7 ? 'running' : 'completed', i * 100)
      if (i < 7) item.last_active_at += 120000
      return { id, interactions: [item], last_active_at: item.last_active_at }
    })
    const interactions = Array.from({ length: 90 }, (_, i) => {
      const n = i + 1
      const item = interaction(
        `turn-${n}`,
        'turn-1',
        i ? `turn-${i}` : null,
        `Code ${n}`,
        routeIds.cinder,
        'completed',
        2000 + i * 1000,
      )
      item.failed_request = [6, 44, 46, 89].includes(n)
      return item
    })
    roots.push({ id: 'turn-1', interactions, last_active_at: interactions.at(-1)!.last_active_at })
    await installObservationFixture(page, false, false, false, undefined, startedAt, roots)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    const rail = page.locator('.turn-rail')
    const current = rail.locator('[aria-current="step"]')
    await expect(rail).toBeVisible()
    await page.getByRole('button', { name: 'Back to latest', exact: true }).click()
    await expect(page.locator('[data-id="short-6"]')).toBeInViewport()
    await expect(page.locator('[data-id="turn-1"]')).not.toBeInViewport()
    await expect(rail.locator('button').last()).toHaveText('·T90')
    await expect(current).toHaveCount(0)
    const pan = async () => {
      const pane = (await page.locator('.svelte-flow__pane').boundingBox())!
      const x = pane.x + pane.width / 2 + 210
      const y = pane.y + pane.height * 0.8
      await page.mouse.move(x, y)
      await page.mouse.down()
      await page.mouse.move(x, y - 332, { steps: 8 })
      await page.mouse.up()
    }
    await rail.getByText('·T1', { exact: true }).click()
    await expect(current).toHaveText('·T1')
    await pan()
    await expect(current).toHaveText('⋮T2–5')
    await rail.getByText('·T6', { exact: true }).click()
    await pan()
    await expect(current).toHaveText('⋮T7–43')
    await rail.getByText('T7–43').click()
    await expect(current).toHaveText('·T7')
    await rail.getByText('·T44', { exact: true }).click()
    await expect(current).toHaveText('·T44')
    await pan()
    await expect(current).toHaveText('·T45')
    await page.locator('[data-id="turn-45"] .turn').click()
    const details = page.getByRole('complementary', { name: 'Observation details' })
    await expect(details).toBeVisible()
    await pan()
    await expect(current).toHaveText('·T45')
    await details.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(current).toHaveText('·T46')
    await rail.hover()
    await page.mouse.wheel(0, -2000)
    await expect.poll(() => rail.evaluate((el) => el.scrollTop)).toBe(0)
    await page.keyboard.press('e')
    await expect(current).toHaveText('·T89')
    expect(await rail.evaluate((el) => el.scrollTop)).toBe(0)
    await pan()
    await expect(current).toHaveText('·T90')
    await expect(current).toBeInViewport()
  })

  test('long canvas keeps the active rail when a shorter chain has the newest heartbeat', async ({ page }) => {
    await page.setViewportSize({ width: 1600, height: 1000 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const roots = Array.from({ length: 14 }, (_, index) => {
      const id = `chain-${index}`
      const length = index === 0 ? 14 : 1 + (index % 2)
      const interactions = Array.from({ length }, (_, i) =>
        interaction(
          `${id}-${i}`,
          id,
          i ? `${id}-${i - 1}` : null,
          `Code ${i + 1}`,
          routeIds.cinder,
          i === length - 1 ? 'running' : 'completed',
          index * 15000 + i * 1000,
        ),
      )
      return { id, interactions, last_active_at: interactions.at(-1)!.last_active_at }
    })
    // 首屏只返回第一条链。先加载短链，避免长链末三轮因首屏最新上下文而固定展开。
    await installObservationFixture(page, false, false, false, undefined, startedAt, roots.reverse())
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    await expect(page.getByRole('button', { name: '14 active' })).toBeVisible()
    const rail = page.locator('.turn-rail')
    await expect(rail).toBeVisible()
    await expect(rail.locator('button')).toHaveText(['·T1', '⋮T2–13', '·T14'])
    await rail.locator('.grouped').click()
    await expect(page.locator('[data-id="chain-0-1"] article')).toHaveClass(/node-selected/)
    await expect(rail.locator('button')).toHaveCount(14)
  })

  test('long canvas keeps capsule keyboard anchor and expanded turns through live append', async ({ page }) => {
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.emulateMedia({ reducedMotion: 'reduce', colorScheme: 'dark' })
    const root = longCanvas()
    const fixture = await installObservationFixture(page, false, false, false, undefined, startedAt, [root])
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    const capsule = page.locator('.observation-canvas .capsule').first()
    await expect(capsule).toBeInViewport()
    await capsule.focus()
    const box = (await capsule.boundingBox())!
    await capsule.press('Enter')
    const first = page.locator('[data-id="turn-2"]')
    await expect(first).toBeFocused()
    const after = (await first.boundingBox())!
    expect(Math.abs(after.y + after.height / 2 - box.y - box.height / 2)).toBeLessThan(1)
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toHaveCount(0)
    const added = interaction('turn-31', root.id, 'turn-30', 'Code 31', routeIds.cinder, 'running', 287000)
    fixture.addInteraction(added)
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 298000,
      interaction_id: added.id,
      run_id: 'run-turn-31',
      rejection_id: null,
      kind: 'run_started',
      payload: {},
    })
    await expect(page.getByRole('button', { name: '2 active' })).toBeVisible()
    await expect(first).toBeInViewport()
    await page.getByRole('button', { name: '2 active' }).click()
    await page
      .locator('.active-list')
      .getByRole('button', { name: /Code 31/ })
      .click()
    await expect(page.locator('[data-id="turn-31"] article')).toHaveClass(/node-selected/)
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toHaveCount(0)
  })

  test('long canvas centers a newly active folded turn without opening details', async ({ page }) => {
    // 让折叠全景放得下整链，确保第六轮所在胶囊确实已挂载。
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const root = longCanvas()
    const fixture = await installObservationFixture(page, false, false, false, undefined, startedAt, [root])
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    await expect(page.locator('.observation-canvas .capsule').first()).toContainText('T2–T11')
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 298000,
      interaction_id: 'turn-6',
      run_id: 'run-turn-6',
      rejection_id: null,
      kind: 'run_started',
      payload: {},
    })
    await page.getByRole('button', { name: '2 active' }).click()
    await page
      .locator('.active-list')
      .getByRole('button', { name: /Code 6\b/ })
      .click()
    const target = page.locator('[data-id="turn-6"]')
    await expect(target.locator('article')).toHaveClass(/node-selected/)
    await expect(target.locator('.preview-trigger').first()).toBeVisible()
    const card = (await target.boundingBox())!,
      pane = (await page.locator('.svelte-flow__pane').boundingBox())!
    expect(Math.abs(card.y + card.height / 2 - pane.y - pane.height / 2)).toBeLessThan(1)
    await expect(page.getByRole('complementary', { name: 'Observation details' })).toHaveCount(0)
  })

  test('long canvas fits mobile and locates a folded interaction', async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    await installObservationFixture(page, false, false, false, undefined, startedAt, [longCanvas()])
    await page.goto('/logs')
    await expect(page.locator('.turn-rail')).toBeHidden()
    await expect(page.locator('[data-id="turn-30"]')).toBeInViewport({ ratio: 0.999 })
    await page.getByRole('combobox', { name: 'Locate interaction' }).click()
    await page.getByRole('option', { name: /Code 6\b/ }).click()
    const target = page.locator('[data-id="turn-6"]')
    await expect(target.locator('article')).toHaveClass(/node-selected/)
    const box = (await target.boundingBox())!,
      pane = (await page.locator('.svelte-flow__pane').boundingBox())!
    expect(Math.abs(box.x + box.width / 2 - pane.x - pane.width / 2)).toBeLessThan(1)
  })

  test('lays out complete root trees and keeps pointer, keyboard, inspector, and overview controls operable', async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1280, height: 800 })
    const fixture = await installObservationFixture(page, true)
    await page.goto('/logs')

    await expect(page.getByText('2 active', { exact: true })).toBeVisible()
    await expect(node(page, 'Delta', 'completed')).toHaveCount(0)
    const initialPane = (await page.locator('.svelte-flow__pane').boundingBox())!
    await page.mouse.move(initialPane.x + initialPane.width / 2, initialPane.y + initialPane.height * 0.9)
    // Reach the entire multi-level fixture, not only its first child row.
    await page.mouse.wheel(0, initialPane.height * 10)
    await expect.poll(() => fixture.forestRequests.some((url) => url.searchParams.has('cursor'))).toBe(true)
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    await expect(page.getByRole('progressbar', { name: 'Loading all chains' })).toBeVisible()
    fixture.releaseRemainingRoots()
    await expect(page.getByRole('progressbar', { name: 'Loading all chains' })).toHaveCount(0)
    await expect(node(page, 'Atlas', 'completed')).toHaveCount(1)

    await expect(async () => {
      const [atlasBox, borealBox, cinderBox, deltaBox] = await page.evaluate(
        (labels) =>
          labels.map((label) => {
            const element = document.querySelector(`.svelte-flow__node[aria-label="${label}"]`)
            return element?.getBoundingClientRect().toJSON() as DOMRect | undefined
          }),
        ['Atlas, Completed', 'Boreal, Waiting for client', 'Cinder, Running', 'Delta, Completed'],
      )
      expect(atlasBox).toBeDefined()
      expect(borealBox).toBeDefined()
      expect(cinderBox).toBeDefined()
      expect(deltaBox).toBeDefined()
      expect(atlasBox!.y).toBeLessThan(borealBox!.y)
      expect(Math.abs(borealBox!.y - cinderBox!.y)).toBeLessThan(8)
      expect(Math.abs(borealBox!.x - cinderBox!.x)).toBeGreaterThan(35)
      // The wide tree occupies the first row; Delta starts after both branches.
      expect(deltaBox!.y).toBeGreaterThan(Math.max(borealBox!.bottom, cinderBox!.bottom))
    }).toPass({ timeout: 5_000 })

    await node(page, 'Atlas', 'completed').getByRole('heading', { name: 'Atlas', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByRole('heading', { name: 'Atlas', level: 2 })).toBeVisible()
    const widthBefore = (await inspector.boundingBox())!.width
    const resize = page.getByRole('slider', { name: 'Resize details panel' })
    await resize.press('ArrowRight')
    await resize.press('ArrowRight')
    await expect.poll(async () => (await inspector.boundingBox())!.width).toBeGreaterThan(widthBefore)
    const widthBeforeDrag = (await inspector.boundingBox())!.width
    const handleBox = (await resize.boundingBox())!
    await page.mouse.move(handleBox.x + handleBox.width / 2, handleBox.y + handleBox.height / 2)
    await page.mouse.down()
    await page.mouse.move(handleBox.x - 30, handleBox.y + handleBox.height / 2)
    await page.mouse.up()
    await expect.poll(async () => (await inspector.boundingBox())!.width).toBeGreaterThan(widthBeforeDrag)
    await page.getByRole('button', { name: 'Close', exact: true }).click()

    await node(page, 'Boreal', 'waiting_client').focus()
    await node(page, 'Boreal', 'waiting_client').press('Enter')
    await expect(inspector.getByRole('heading', { name: 'Boreal', level: 2 })).toBeVisible()
    await page.getByRole('button', { name: 'Close', exact: true }).click()

    await page.getByRole('button', { name: 'Show minimap' }).click()
    await expect(page.getByLabel('Interaction chains minimap')).toBeVisible()
    await page.getByRole('button', { name: 'Hide minimap' }).click()
    await expect(page.getByLabel('Interaction chains minimap')).toHaveCount(0)

    const pane = page.locator('.svelte-flow__pane')
    const paneBox = (await pane.boundingBox())!
    const pointer = { x: paneBox.x + paneBox.width * 0.58, y: paneBox.y + paneBox.height * 0.52 }
    const beforeZoom = await viewportTransform(page)
    const localPointer = { x: pointer.x - paneBox.x, y: pointer.y - paneBox.y }
    const worldUnderPointer = {
      x: (localPointer.x - beforeZoom.x) / beforeZoom.zoom,
      y: (localPointer.y - beforeZoom.y) / beforeZoom.zoom,
    }
    await page.mouse.move(pointer.x, pointer.y)
    await page.mouse.wheel(0, -260)
    await expect.poll(async () => (await viewportTransform(page)).zoom).toBeGreaterThan(beforeZoom.zoom)
    const afterZoom = await viewportTransform(page)
    expect(Math.abs(worldUnderPointer.x * afterZoom.zoom + afterZoom.x - localPointer.x)).toBeLessThan(6)
    expect(Math.abs(worldUnderPointer.y * afterZoom.zoom + afterZoom.y - localPointer.y)).toBeLessThan(6)

    await page.mouse.move(pointer.x, pointer.y)
    await page.mouse.down()
    await page.mouse.move(pointer.x + 90, pointer.y + 45, { steps: 5 })
    await page.mouse.up()
    await expect.poll(async () => (await viewportTransform(page)).x).not.toBe(afterZoom.x)
  })

  function emitNova(fixture: Awaited<ReturnType<typeof installObservationFixture>>) {
    fixture.addInteraction(interaction('new-root', 'root-new', null, 'Nova', routeIds.cinder, 'running', 299_050))
    fixture.emit({
      sequence: 12,
      occurred_at: startedAt + 299_050,
      interaction_id: 'new-root',
      run_id: 'run-new-root',
      rejection_id: null,
      kind: 'run_started',
      payload: {},
    })
  }

  test('auto follow ignores preview updates and centers a newly visible root', async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    const offsetFromCenter = (label: string) =>
      page.evaluate((nodeLabel) => {
        const element = document.querySelector(`.svelte-flow__node[aria-label="${nodeLabel}"]`)
        if (!element) return Number.POSITIVE_INFINITY
        const pane = document.querySelector('.svelte-flow__pane')!.getBoundingClientRect()
        const box = element.getBoundingClientRect()
        return Math.hypot(
          box.x + box.width / 2 - (pane.x + pane.width / 2),
          box.y + box.height / 2 - (pane.y + pane.height / 2),
        )
      }, label)

    await expect.poll(() => offsetFromCenter('Cinder, Running')).toBeLessThan(6)
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-boreal',
      run_id: 'run-interaction-boreal',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: ' Boreal follow-up',
        parts: [{ type: 'text', text: ' Boreal follow-up' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    await expect(node(page, 'Boreal', 'waiting_client').locator('article')).toContainText('Boreal follow-up')
    expect(await offsetFromCenter('Cinder, Running')).toBeLessThan(6)
    emitNova(fixture)
    await expect.poll(() => offsetFromCenter('Nova, Running')).toBeLessThan(6)
    await page.getByRole('button', { name: '3 active' }).click()
    await page
      .locator('.active-list')
      .getByRole('button', { name: /Boreal/ })
      .click()
    await expect.poll(() => offsetFromCenter('Boreal, Waiting for client')).toBeLessThan(6)
  })

  test('mobile fits four columns and active Code Maple targets its third turn even offscreen', async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const maple = 'MapleRidgeClearRiverStonePathOpen'
    const roots = ['PineLane', maple, 'OakLane', 'ElmLane', 'BirchLane', 'AshLane'].map((id, index) => {
      const interactions = Array.from({ length: [2, 3, 2, 1, 1, 1][index] }, (_, turn) =>
        interaction(
          `${index}-${turn}`,
          id,
          turn ? `${index}-${turn - 1}` : null,
          'Code',
          routeIds.cinder,
          index === 1 && turn === 2 ? 'waiting_client' : index === 3 ? 'running' : 'completed',
          index * 30000 + turn * 1000,
        ),
      )
      return { id, interactions, last_active_at: interactions.at(-1)!.last_active_at }
    })
    const fixture = await installObservationFixture(page, false, false, false, undefined, startedAt, roots)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains' }).click()
    const pane = page.locator('.svelte-flow__pane')
    const cards = page.locator('.svelte-flow__node')
    await expect(cards).toHaveCount(10)
    const bounds = (await pane.boundingBox())!
    const boxes = await cards.evaluateAll((elements) => elements.map((e) => e.getBoundingClientRect().toJSON()))
    const left = Math.min(...boxes.map((b) => b.left)) - bounds.x
    const right = bounds.x + bounds.width - Math.max(...boxes.map((b) => b.right))
    expect(Math.min(left, right)).toBeGreaterThan(4)
    expect(Math.abs(left - right)).toBeLessThan(2)
    const target = page.locator('.svelte-flow__node[data-id="1-2"]')
    await expect(target.getByText('Maple', { exact: true })).toHaveAttribute('title', new RegExp(`${maple}.*1-2`, 's'))
    await page.getByRole('combobox', { name: 'Locate interaction' }).click()
    await expect(page.getByRole('option', { name: /Code.*Maple.*Waiting for client/ })).toHaveCount(1)
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: 'Back to latest', exact: true }).click()
    await expect(target).toHaveCount(0)
    await page.getByRole('button', { name: '2 active' }).click()
    await page.getByRole('button', { name: /Code.*Maple.*Waiting for client/ }).click()
    await expect(page.locator('.active-list')).toHaveCount(0)
    await expect(target.locator('article')).toHaveClass(/node-selected/)
    const box = (await target.boundingBox())!
    expect(Math.abs(box.x + box.width / 2 - bounds.x - bounds.width / 2)).toBeLessThan(1)
    expect(Math.abs(box.y + box.height / 2 - bounds.y - bounds.height / 2)).toBeLessThan(1)
    const before = await viewportTransform(page)
    emitNova(fixture)
    await expect(page.getByRole('button', { name: 'New chains · Resume follow' })).toBeVisible()
    expect(await viewportTransform(page)).toEqual(before)
    expect(fixture.detailRequests).toHaveLength(0)
  })

  test('hovering a preview protects the camera when a new root arrives', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    const output = node(page, 'Cinder', 'running').getByRole('button', { name: 'Model output', exact: true })
    await output.hover()
    await expect(page.getByRole('tooltip')).toBeVisible()
    const before = await viewportTransform(page)
    emitNova(fixture)
    await expect(page.getByRole('button', { name: '3 active' })).toBeVisible()
    await page.clock.pauseAt(startedAt + 300_000)
    await page.clock.runFor(300)
    await expect(page.getByRole('tooltip')).toBeVisible()
    expect(await viewportTransform(page)).toEqual(before)
  })

  test('preserves causal roots through filters while live activity pauses and resumes follow', async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 })
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()

    await node(page, 'Atlas', 'completed').getByRole('heading', { name: 'Atlas', exact: true }).click()
    await page.getByRole('button', { name: 'Close', exact: true }).click()
    fixture.emit({
      sequence: 11,
      occurred_at: startedAt + 299_000,
      interaction_id: 'interaction-cinder',
      run_id: 'run-interaction-cinder',
      rejection_id: null,
      kind: 'client_visible_content',
      payload: {
        text: 'new visible activity',
        parts: [{ type: 'text', text: 'new visible activity' }],
        item: 'text:0',
        block_id: 'block:0',
        complete: true,
      },
    })
    const follow = page.getByRole('button', { name: 'New chains · Resume follow' })
    await expect(node(page, 'Cinder', 'running').locator('article')).toContainText('new visible activity')
    await expect(follow).toHaveCount(0)
    emitNova(fixture)
    await expect(follow).toBeVisible({ timeout: 5_000 })
    await follow.click()
    await expect(follow).toHaveCount(0)
    await expect(page.getByText('3 active', { exact: true })).toBeVisible()

    await page.getByRole('button', { name: 'Filters' }).click()
    await page.getByLabel('Status', { exact: true }).click()
    await page.getByRole('option', { name: 'Completed', exact: true }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect(node(page, 'Atlas', 'completed')).toBeVisible()
    await expect(node(page, 'Boreal', 'waiting_client')).toBeVisible()
    await expect(node(page, 'Cinder', 'running')).toBeVisible()
    await expect(node(page, 'Atlas', 'completed').locator('article')).toHaveCSS('opacity', '1')
    await expect(node(page, 'Boreal', 'waiting_client').locator('article')).toHaveCSS('opacity', '0.42')
    await expect(node(page, 'Cinder', 'running').locator('article')).toHaveCSS('opacity', '0.42')
    fixture.emit(
      {
        sequence: 13,
        occurred_at: startedAt + 299_100,
        interaction_id: 'interaction-cinder',
        run_id: 'run-interaction-cinder',
        rejection_id: null,
        kind: 'run_finished',
        payload: { status: 'completed', delivery: { delivered: true } },
      },
      'Completed through a filtered summary',
    )
    await expect(node(page, 'Cinder', 'completed').locator('article')).toContainText(
      'Completed through a filtered summary',
    )
    await expect(node(page, 'Cinder', 'completed').locator('article')).toHaveCSS('opacity', '1')
    await expect(page.getByText('1 active', { exact: true })).toBeVisible()
    await expect(node(page, 'Boreal', 'waiting_client')).toBeVisible()
    expect(fixture.summaryRequests.at(-1)?.searchParams.get('status')).toBe('completed')
    expect(fixture.detailRequests).toHaveLength(1)

    expect(
      fixture.forestRequests.every((url) => url.searchParams.has('start_at') && url.searchParams.has('end_at')),
    ).toBe(true)
  })

  test('fullscreen preserves the selected interaction and exits by button or Escape', async ({ page }) => {
    await installObservationFixture(page)
    await page.goto('/logs')
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    await node(page, 'Atlas', 'completed').getByRole('heading', { name: 'Atlas', exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await page.getByRole('button', { name: 'Enter fullscreen', exact: true }).click()
    await expect(inspector.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    await page.getByRole('button', { name: /^Choose date and time range:/ }).click()
    const rangeDialog = page.getByRole('dialog', { name: /^Choose date and time range:/ })
    await expect(rangeDialog.getByRole('button', { name: /^Start time/ })).toBeVisible()
    await expect(rangeDialog.getByRole('slider')).toHaveCount(2)
    await page.keyboard.press('Escape')
    await expect(rangeDialog).toBeHidden()
    await expect(page.getByRole('button', { name: 'Exit fullscreen', exact: true })).toBeVisible()
    await page.getByRole('button', { name: /^Choose date and time range:/ }).click()
    await rangeDialog.getByRole('button', { name: 'Cancel', exact: true }).click()
    await page.getByRole('button', { name: 'Exit fullscreen', exact: true }).click()
    await expect(page.getByRole('button', { name: 'Enter fullscreen', exact: true })).toBeVisible()
    await page.getByRole('button', { name: 'Enter fullscreen', exact: true }).click()
    await expect(page.getByRole('button', { name: 'Exit fullscreen', exact: true })).toBeVisible()
    await page.keyboard.press('Escape')
    await expect(page.getByRole('button', { name: 'Enter fullscreen', exact: true })).toBeVisible()
    await expect(inspector.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    await inspector.getByRole('button', { name: 'Close', exact: true }).click()
    await page.setViewportSize({ width: 390, height: 740 })
    await page.getByRole('button', { name: 'Enter fullscreen', exact: true }).click()
    await expect(page.getByRole('button', { name: 'Exit fullscreen', exact: true })).toBeVisible()
    await node(page, 'Atlas', 'completed').focus()
    await node(page, 'Atlas', 'completed').press('Enter')
    const mobileInspector = page.getByRole('dialog', { name: 'Observation details' })
    await expect(mobileInspector.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    await mobileInspector.getByRole('button', { name: 'Close', exact: true }).click()
    await page.getByRole('button', { name: 'Exit fullscreen', exact: true }).click()
  })

  test('presets send bounded durations and custom local ranges reject more than 24 hours', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await expect
      .poll(() => {
        const params = fixture.forestRequests.at(-1)?.searchParams
        return Number(params?.get('end_at')) - Number(params?.get('start_at'))
      })
      .toBe(600_000)
    await expect(
      page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]'),
    ).toHaveAccessibleName(/^Choose date and time range: 10 minutes .* → Live$/)
    const presets = [
      ['5 minutes', 300_000],
      ['10 minutes', 600_000],
      ['30 minutes', 1_800_000],
      ['1 hour', 3_600_000],
      ['4 hours', 14_400_000],
      ['12 hours', 43_200_000],
      ['24 hours', DAY],
    ] as const
    for (const [label, duration] of presets) {
      await page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]').click()
      await page.locator('[data-date-time-range-picker]').getByRole('button', { name: label, exact: true }).click()
      await expect
        .poll(() => {
          const params = fixture.forestRequests.at(-1)?.searchParams
          return Number(params?.get('end_at')) - Number(params?.get('start_at'))
        })
        .toBe(duration)
    }
    // The last option leaves the pointer over Cinder's input preview after
    // the menu closes and the forest relayouts. Leave the canvas before
    // dismissing its tooltip so it cannot cover the custom-range control.
    await page.mouse.move(0, 0)
    await page.keyboard.press('Escape')
    await expect(page.getByRole('tooltip')).toBeHidden()
    await page.getByRole('button', { name: /^Choose date and time range:/ }).click()
    const dialog = page.getByRole('dialog', { name: /^Choose date and time range:/ })
    const start = localRangeValue(-DAY)
    const end = localRangeValue(0)
    await setEndpoint(dialog, 'Start', end)
    await setEndpoint(dialog, 'End', localRangeValue(360_000))
    await expect(dialog.getByRole('button', { name: 'Apply', exact: true })).toBeDisabled()
    await setEndpoint(dialog, 'Start', start)
    await setEndpoint(dialog, 'End', localRangeValue(60_000))
    await expect(dialog.getByRole('button', { name: 'Apply', exact: true })).toBeDisabled()
    await setEndpoint(dialog, 'End', end)
    await dialog.getByRole('button', { name: 'Apply', exact: true }).click()
    await expect(dialog).toBeHidden()
    const expected = await page.evaluate(
      ([start, end]) => [new Date(start).getTime(), new Date(end).getTime()],
      [start, end],
    )
    await expect
      .poll(() => {
        const params = fixture.forestRequests.at(-1)?.searchParams
        return [Number(params?.get('start_at')), Number(params?.get('end_at'))]
      })
      .toEqual(expected)
  })

  test('time commands keep a fixed project window adjacent and never advance into the future', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.setViewportSize({ width: 320, height: 720 })
    await page.goto('/projects/default/logs')
    const group = page.getByRole('group', { name: 'Time range', exact: true })
    const older = group.getByRole('button', { name: 'Older', exact: true })
    const newer = group.getByRole('button', { name: 'Newer', exact: true })
    const range = group.getByRole('button', { name: 'Choose date and time range' })
    await expect(newer).toBeDisabled()
    await expect(older).toBeEnabled()
    // Playwright also matches ordinary buttons without aria-pressed for pressed: false.
    for (const command of [older, range, newer]) await expect(command).not.toHaveAttribute('aria-pressed')
    await range.press('Enter')
    const dialog = page.getByRole('dialog', { name: /^Choose date and time range:/ })
    await setEndpoint(dialog, 'Start', localRangeValue(0))
    await setEndpoint(dialog, 'End', localRangeValue(240_000))
    await dialog.getByRole('button', { name: 'Apply' }).click()
    const windowRequest = () => {
      const query = fixture.forestRequests.at(-1)?.searchParams
      return [query?.get('project_id'), Number(query?.get('start_at')), Number(query?.get('end_at'))]
    }
    await expect.poll(windowRequest).toEqual(['default', startedAt, startedAt + 240_000])
    await expect(older).toBeEnabled()
    await expect(newer).toBeEnabled()
    await older.press('Space')
    await expect.poll(windowRequest).toEqual(['default', startedAt - 240_000, startedAt])
    await newer.click()
    await expect.poll(windowRequest).toEqual(['default', startedAt, startedAt + 240_000])
    await expect(range).toBeInViewport({ ratio: 1 })
    await expect.poll(() => new URL(page.url()).searchParams.get('end_at')).toBe(String(startedAt + 240_000))
    await expect(older).toBeEnabled()
    await expect(newer).toBeEnabled()
    for (const command of [older, range, newer]) await expect(command).not.toHaveAttribute('aria-pressed')

    // W1 的较新命令在下一整段超过当前时间时回到实时，不发送未来时间。
    await newer.click()
    await expect(range).toHaveAccessibleName(/→ Live$/)
    await expect(newer).toBeDisabled()
    await expect.poll(() => windowRequest().slice(1)).toEqual([startedAt + 60_000, startedAt + 300_000])
  })

  test('live presets expire old roots while an applied custom range stays fixed', async ({ page }) => {
    const fixture = await installObservationFixture(page)
    await page.goto('/logs')
    await page.getByRole('group', { name: 'Time range', exact: true }).locator('button[aria-expanded]').click()
    await page.locator('[data-date-time-range-picker]').getByRole('button', { name: '5 minutes', exact: true }).click()
    await expect(node(page, 'Atlas', 'completed')).toBeVisible()
    await expect(page.locator('[data-time-window-picker] button[aria-expanded]')).toHaveCSS(
      'font-variant-numeric',
      'tabular-nums',
    )
    await expect(page.locator('.canvas-progress')).toHaveCSS('font-variant-numeric', 'tabular-nums')
    await expect(page.locator('.usage-grid').first()).toHaveCSS('font-variant-numeric', 'tabular-nums')
    const loaded = fixture.forestRequests.length
    await page.clock.setSystemTime(startedAt + 900_000)
    await expect(node(page, 'Atlas', 'completed')).toHaveCount(0)
    expect(fixture.forestRequests).toHaveLength(loaded)
    await expect
      .poll(() => {
        const params = fixture.forestRequests.at(-1)?.searchParams
        return Number(params?.get('end_at')) - Number(params?.get('start_at'))
      })
      .toBe(300_000)

    await page.getByRole('button', { name: /^Choose date and time range:/ }).click()
    const dialog = page.getByRole('dialog', { name: /^Choose date and time range:/ })
    await dialog.getByRole('button', { name: 'Apply', exact: true }).click()
    await expect(dialog).toBeHidden()
    const fixed = fixture.forestRequests.at(-1)!.searchParams
    await page.clock.setSystemTime(startedAt + DAY * 2)
    await page.getByRole('button', { name: 'Refresh and pin the latest time range' }).click()
    await expect
      .poll(() => {
        const params = fixture.forestRequests.at(-1)!.searchParams
        return [params.get('start_at'), params.get('end_at')]
      })
      .toEqual([fixed.get('start_at'), fixed.get('end_at')])
  })

  test('retains the selected observation and detail tab across mobile and desktop layouts', async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 })
    await page.emulateMedia({ reducedMotion: 'reduce' })
    const fixture = await installObservationFixture(page, false, true)
    await page.goto('/logs')
    // Atlas is outside the initial latest-interaction camera. Fit the forest before
    // keyboard navigation so viewport culling cannot replace the focused node.
    await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
    await expect(node(page, 'Ember', 'completed')).toBeVisible()
    const selectedNode = node(page, 'Atlas', 'completed')
    await expect(selectedNode.getByRole('heading', { name: 'Atlas', exact: true })).toBeVisible()
    await selectedNode.focus()
    await expect(selectedNode).toBeFocused()
    await selectedNode.press('Enter')
    const desktop = page.getByRole('complementary', { name: 'Observation details' })
    await expect(desktop.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    expect(fixture.detailRequests.map((url) => url.pathname)).toEqual([
      '/api/v1/observations/interactions/interaction-atlas',
    ])
    await desktop.getByRole('tab', { name: 'Diagnostics' }).click()
    await expect(desktop.getByRole('tabpanel', { name: 'Diagnostics', exact: true })).toBeVisible()

    await page.setViewportSize({ width: 390, height: 740 })
    const mobile = page.getByRole('dialog', { name: 'Observation details' })
    await expect(mobile.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    await expect(mobile.getByRole('tab', { name: 'Diagnostics' })).toHaveAttribute('aria-selected', 'true')
    await expect(mobile.getByRole('tabpanel', { name: 'Diagnostics', exact: true })).toBeVisible()
    await expect(desktop).toBeHidden()

    await page.setViewportSize({ width: 1280, height: 800 })
    await expect(desktop.getByRole('heading', { name: 'Atlas', exact: true, level: 2 })).toBeVisible()
    await expect(desktop.getByRole('tab', { name: 'Diagnostics' })).toHaveAttribute('aria-selected', 'true')
    await expect(desktop.getByRole('tabpanel', { name: 'Diagnostics', exact: true })).toBeVisible()
    await expect(mobile).toBeHidden()
    await desktop.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(selectedNode).toBeFocused()
  })

  for (const entry of ['system settings', 'global request history']) {
    test(`refreshes retained flight-recorder bytes after clearing history from ${entry}`, async ({ page }) => {
      await installObservationFixture(page)
      let retainedBytes = 1_181_116_006
      await page.route('**/api/v1/observations/**', async (route) => {
        const request = route.request()
        const path = new URL(request.url()).pathname.replace('/api/v1', '')
        if (path === '/observations/debug' && request.method() === 'GET') {
          await route.fulfill({
            json: {
              data: {
                always_on: true,
                rolling_window_secs: 3600,
                rolling_bytes: retainedBytes,
                pinned_bytes: 0,
                retained_bytes: retainedBytes,
                pinned_error_count: 0,
                partial_trace_count: 0,
                retention_days: 7,
              },
            },
          })
          return
        }
        if (path === '/observations/history' && request.method() === 'DELETE') {
          retainedBytes = 0
          await route.fulfill({ json: { data: { deleted_interactions: 3, deleted_rejections: 0, skipped_active: 0 } } })
          return
        }
        await route.fallback()
      })

      await page.goto('/settings?view=advanced')
      const diagnostics = page.getByRole('region', { name: 'Diagnostics' })
      await expect(diagnostics).toContainText('1.1 GiB')
      const sections = page.getByRole('navigation', { name: 'Settings sections' })
      await sections.getByRole('link', { name: 'Data' }).click()
      await page.getByRole('button', { name: 'Clear history', exact: true }).click()
      const confirm = page.getByRole('alertdialog', { name: 'Clear history' })
      await expect(confirm).toContainText('Usage statistics are not deleted')
      await confirm.getByRole('button', { name: 'Cancel' }).click()
      await sections.getByRole('link', { name: 'Advanced' }).click()
      await expect(diagnostics).toContainText('1.1 GiB')
      if (entry === 'system settings') {
        await sections.getByRole('link', { name: 'Data' }).click()
        await page.getByRole('button', { name: 'Clear history', exact: true }).click()
      } else {
        await page.goto('/admin/logs')
        await page.getByRole('button', { name: 'More actions', exact: true }).click()
        await page.getByRole('menuitem', { name: 'Clear history', exact: true }).click()
      }
      await page
        .getByRole('alertdialog', { name: 'Clear history' })
        .getByRole('button', { name: 'Clear history', exact: true })
        .click()
      await expect(page.getByRole('alertdialog', { name: 'Clear history' })).toBeHidden()
      if (entry === 'system settings') await sections.getByRole('link', { name: 'Advanced' }).click()
      else await page.goto('/admin/settings?view=advanced')
      await expect(diagnostics).toContainText('Last hour: 0 B')
      await expect(diagnostics).not.toContainText('GiB')
    })
  }

  for (const first of ['recording', 'diagnostics']) {
    test(`toggles on-demand performance recording when ${first} loads first`, async ({ page }) => {
      const fixture = await installObservationFixture(page)
      const gate = Promise.withResolvers<void>()
      const delayed = first === 'recording' ? 'observations/debug' : 'performance/recording'
      await page.route(
        `**/api/v1/${delayed}`,
        async (route) => {
          await gate.promise
          await route.fallback()
        },
        { times: 1 },
      )
      const recordingSwitch = page.getByRole('switch', { name: 'Performance recording' })
      const clearDebug = page.getByRole('button', { name: 'Clear debug data' })
      try {
        await page.goto('/settings?view=advanced')
        await expect(first === 'recording' ? recordingSwitch : clearDebug).toBeEnabled()
      } finally {
        gate.resolve()
      }
      await expect(clearDebug).toBeEnabled()
      await expect(recordingSwitch).toBeEnabled()
      await expect(recordingSwitch).not.toBeChecked()

      await recordingSwitch.click()
      await expect(recordingSwitch).toBeChecked()
      await expect(page.getByText('Recording (15m 0s left)')).toBeVisible()
      expect(fixture.debugWrites).toEqual([{ enabled: true, confirmed: true }])
      await recordingSwitch.click()
      await expect(recordingSwitch).not.toBeChecked()
      await expect(page.getByText('Recording (15m 0s left)')).toBeHidden()
      expect(fixture.debugWrites.at(-1)).toEqual({ enabled: false, confirmed: true })
    })
  }

  test('diagnostic clear conflict keeps verification locked but dialog cancellable', async ({ page }) => {
    await installObservationFixture(page)
    let reads = 0
    const gate = Promise.withResolvers<void>()
    await page.route('**/api/v1/observations/debug', async (route) => {
      if (route.request().method() === 'DELETE')
        return route.fulfill({ status: 409, json: { code: 'HTTP_409', message: 'private', commit_state: 'none' } })
      if (++reads === 2) await gate.promise
      await route.fallback()
    })
    await page.goto('/settings?view=advanced')
    const clear = page.getByRole('button', { name: 'Clear debug data', exact: true })
    await clear.click()
    const dialog = page.getByRole('alertdialog')
    try {
      const confirm = dialog.getByRole('button', { name: 'Clear debug data' })
      await confirm.click()
      await expect.poll(() => reads).toBe(2)
      await expect(confirm).toBeDisabled()
      await dialog.getByRole('button', { name: 'Cancel' }).click()
      await expect(dialog).toBeHidden()
      await expect(clear).toBeDisabled()
    } finally {
      gate.resolve()
    }
    await expect(clear).toBeEnabled()
  })

  test('performance recording conflicts refresh only recording and export a ZIP', async ({ page }) => {
    await installObservationFixture(page)
    let writes = 0
    let reads = 0
    let debugReads = 0
    const verify = Promise.withResolvers<void>()
    await page.route('**/api/v1/observations/debug', async (route) => {
      debugReads++
      await route.fallback()
    })
    await page.route('**/api/v1/performance/recording', async (route) => {
      if (route.request().method() === 'PUT') {
        writes++
        await route.fulfill({
          status: 409,
          json: { code: 'HTTP_409', message: 'private diagnostic', commit_state: 'none' },
        })
      } else {
        reads++
        if (reads === 2) await verify.promise
        await route.fallback()
      }
    })
    const zip = Buffer.alloc(22)
    zip.writeUInt32LE(0x06054b50)
    await page.route('**/api/v1/performance/export', (route) =>
      route.fulfill({ contentType: 'application/zip', body: zip }),
    )
    await page.goto('/settings?view=advanced')
    await expect(page.getByRole('button', { name: 'Clear debug data' })).toBeEnabled()
    const recording = page.getByRole('switch', { name: 'Performance recording' })
    await recording.click()
    await expect.poll(() => reads).toBe(2)
    await expect(recording).not.toBeChecked()
    await expect(recording).toBeDisabled()
    verify.resolve()
    await expect(recording).toBeEnabled()
    expect(writes).toBe(1)
    expect(debugReads).toBe(1)
    await expect(page.getByText('private diagnostic')).toHaveCount(0)
    const download = page.waitForEvent('download')
    await page.getByRole('button', { name: 'Download performance data' }).click()
    expect((await download).suggestedFilename()).toBe('stravia-performance.zip')
  })

  test('retries a failed recording query without blocking flight recorder controls', async ({ page }) => {
    await installObservationFixture(page)
    let failing = true
    await page.route('**/api/v1/performance/recording', async (route) => {
      if (failing) await route.fulfill({ status: 503, json: { error: 'Recording unavailable' } })
      else await route.fallback()
    })
    await page.goto('/settings?view=advanced')
    const diagnostics = page.getByRole('region', { name: 'Diagnostics' })
    await expect(diagnostics).toContainText('Request failed')
    await expect(diagnostics.getByRole('button', { name: 'Clear debug data' })).toBeEnabled()
    const recordingSwitch = diagnostics.getByRole('switch', { name: 'Performance recording' })
    await expect(recordingSwitch).toBeHidden()
    failing = false
    await diagnostics.getByRole('button', { name: 'Retry' }).click()
    await expect(recordingSwitch).toBeEnabled()
    await expect(diagnostics).not.toContainText('Request failed')
  })

  test.describe('touch input', () => {
    test.use({ hasTouch: true })

    test('tapping either preview opens bounded scrollable content without opening the inspector', async ({ page }) => {
      await page.setViewportSize({ width: 390, height: 740 })
      await installObservationFixture(page)
      await page.goto('/logs')
      await page.getByRole('button', { name: 'Load and show all chains', exact: true }).click()
      const card = node(page, 'Atlas', 'completed')
      const tooltip = page.getByRole('tooltip')
      for (const [label, text] of [
        ['User input', 'Atlas user question'],
        ['Model output', 'Atlas client-visible answer'],
      ]) {
        await card.getByRole('button', { name: label, exact: true }).tap()
        await expect(tooltip).toContainText(text)
        await expect(page.getByRole('dialog', { name: 'Observation details' })).toBeHidden()
        const box = (await tooltip.boundingBox())!
        expect(box.x).toBeGreaterThanOrEqual(0)
        expect(box.x + box.width).toBeLessThanOrEqual(391)
        expect(box.y).toBeGreaterThanOrEqual(0)
        expect(box.y + box.height).toBeLessThanOrEqual(741)
        // 标题可能被提示框遮住，侧边轻触也可能触发翻页；点画布底部控件右侧的留白。
        const viewport = page.viewportSize()!
        await page.touchscreen.tap(viewport.width - 12, viewport.height - 12)
        await expect(tooltip).toBeHidden()
      }
      await card.getByRole('button', { name: 'User input', exact: true }).tap()
      await page.keyboard.press('Escape')
      await expect(tooltip).toBeHidden()
      await expect(page.getByRole('dialog', { name: 'Observation details' })).toBeHidden()
    })

    test('uses a full-screen touch inspector, confirms every Debug enable, and honors reduced motion', async ({
      page,
    }) => {
      await page.setViewportSize({ width: 390, height: 740 })
      await page.emulateMedia({ reducedMotion: 'reduce' })
      const fixture = await installObservationFixture(page)
      await page.goto('/logs')

      const runningDot = node(page, 'Cinder', 'running').locator('[data-status="running"] .status-dot')
      const waitingDot = node(page, 'Boreal', 'waiting_client').locator('[data-status="waiting_client"] .status-dot')
      await expect(runningDot).toHaveCSS('animation-name', 'none')
      await expect(waitingDot).toHaveCSS('animation-name', 'none')

      const selectedNode = node(page, 'Cinder', 'running')
      await selectedNode.focus()
      await selectedNode.press('Enter')
      const inspector = page.getByRole('dialog', { name: 'Observation details' })
      await expect(inspector.getByRole('heading', { name: 'Cinder', level: 2 })).toBeVisible()
      const inspectorBox = (await inspector.boundingBox())!
      expect(inspectorBox.x).toBeLessThanOrEqual(1)
      expect(inspectorBox.width).toBeGreaterThanOrEqual(389)
      await expect(page.getByRole('slider', { name: 'Resize details panel' })).toBeHidden()
      const close = inspector.getByRole('button', { name: 'Close', exact: true })
      await expect(close).toBeFocused()
      await close.press('Shift+Tab')
      await expect(close).not.toBeFocused()
      await expect.poll(() => inspector.evaluate((element) => element.contains(document.activeElement))).toBe(true)
      await page.keyboard.press('Tab')
      await expect(close).toBeFocused()
      await page.keyboard.press('Escape')
      await expect(inspector).toBeHidden()
      await expect(selectedNode).toBeFocused()
      await selectedNode.press('Enter')
      await close.click()
      await expect(inspector).toBeHidden()
      await expect(selectedNode).toBeFocused()

      await page.goto('/settings?view=advanced')
      const recordingSwitch = page.getByRole('switch', { name: 'Performance recording' })
      await recordingSwitch.click()
      await expect(recordingSwitch).toBeChecked()
      expect(fixture.debugWrites).toEqual([{ enabled: true, confirmed: true }])
      await recordingSwitch.click()
      await expect(recordingSwitch).not.toBeChecked()
      expect(fixture.debugWrites.at(-1)).toEqual({ enabled: false, confirmed: true })
      await page.goto('/logs')
      await page.locator('.svelte-flow__pane').scrollIntoViewIfNeeded()
      const paneBox = (await page.locator('.svelte-flow__pane').boundingBox())!
      const centerX = paneBox.x + paneBox.width / 2
      const centerY = paneBox.y + paneBox.height / 2
      const beforePinch = await viewportTransform(page)
      const session = await page.context().newCDPSession(page)
      await session.send('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 2 })
      await session.send('Input.dispatchTouchEvent', {
        type: 'touchStart',
        touchPoints: [
          { x: centerX - 25, y: centerY, id: 0 },
          { x: centerX + 25, y: centerY, id: 1 },
        ],
      })
      await session.send('Input.dispatchTouchEvent', {
        type: 'touchMove',
        touchPoints: [
          { x: centerX - 50, y: centerY, id: 0 },
          { x: centerX + 50, y: centerY, id: 1 },
        ],
      })
      await session.send('Input.dispatchTouchEvent', {
        type: 'touchMove',
        touchPoints: [
          { x: centerX - 75, y: centerY, id: 0 },
          { x: centerX + 75, y: centerY, id: 1 },
        ],
      })
      await session.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] })
      await expect.poll(async () => (await viewportTransform(page)).zoom).not.toBe(beforePinch.zoom)
      await session.detach()
    })
  })

  test('lists failed upstream attempts with result filtering and attempt-level diagnostics', async ({ page }) => {
    await installObservationFixture(page)
    const started = startedAt + 120_000
    const summary = {
      id: 'attempt-1',
      run_id: 'run-upstream',
      interaction_id: null,
      root_id: null,
      request_id: 'req-upstream',
      backend_kind: 'provider',
      started_at: started,
      duration_ms: 1_250,
      provider_id: null,
      provider_name: 'Ember Provider',
      upstream_model: 'ember-upstream-v1',
      model: 'ember-route',
      model_display_name: 'Ember Pro',
      api_key_id: null,
      api_key_name: 'Ops key',
      client: null,
      error: {
        source: 'upstream',
        code: 'upstream_unavailable',
        message: 'Upstream overloaded',
        status_code: 529,
        upstream_code: 'overloaded_error',
      },
      outcome: 'caused_failure',
      debug_status: 'none',
      observation_gap: false,
    }
    const upstreamRequests: URL[] = []
    await page.route('**/api/v1/observations/upstream-errors**', async (route) => {
      const url = new URL(route.request().url())
      if (/\/upstream-errors\/[^/]+$/.test(url.pathname)) {
        await route.fulfill({
          json: {
            data: {
              error: summary,
              attempts: [
                {
                  id: 'attempt-0',
                  started_at: started - 5_000,
                  duration_ms: 420,
                  status: 'failed',
                  backend_kind: 'provider',
                  provider_id: null,
                  provider_name: 'Ember Provider',
                  upstream_model: 'ember-upstream-v1',
                  status_code: 503,
                  error_code: 'overloaded',
                  error_source: 'upstream',
                },
                {
                  id: 'attempt-1',
                  started_at: started,
                  duration_ms: 1_250,
                  status: 'failed',
                  backend_kind: 'provider',
                  provider_id: null,
                  provider_name: 'Ember Provider',
                  upstream_model: 'ember-upstream-v1',
                  status_code: 529,
                  error_code: 'overloaded_error',
                  error_source: 'upstream',
                },
              ],
              events: [],
              trace: null,
              snapshot_sequence: 10,
            },
          },
        })
        return
      }
      upstreamRequests.push(url)
      await route.fulfill({ json: { data: { items: [summary], total: 1, next_cursor: null, snapshot_sequence: 10 } } })
    })
    await page.goto('/logs')
    await page.getByRole('tab', { name: 'Upstream Errors', exact: true }).click()
    const table = page.getByRole('table', { name: 'Upstream Errors', exact: true })
    await expect(table.getByRole('columnheader')).toHaveText([
      'Time',
      'Execution backend',
      'Upstream model',
      'Model',
      'Client / API key',
      'Status',
      'Error',
      'Result',
      'Duration',
    ])
    const row = table.getByRole('button', { name: logTime(started), exact: true }).locator('xpath=ancestor::tr[1]')
    await expect(row).toContainText('Ember Provider')
    await expect(row).toContainText('ember-upstream-v1')
    await expect(row).toContainText('Ember Pro')
    await expect(row).toContainText('529')
    await expect(row).toContainText('Upstream overloaded')
    await expect(row).toContainText('Caused request failure')

    await page.getByRole('button', { name: 'Filters' }).click()
    await page.getByLabel('Result', { exact: true }).click()
    await page.getByRole('option', { name: 'Caused request failure', exact: true }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect.poll(() => upstreamRequests.at(-1)?.searchParams.get('outcome')).toBe('caused_failure')

    await table.getByRole('button', { name: logTime(started), exact: true }).click()
    const inspector = page.getByRole('complementary', { name: 'Observation details' })
    await expect(inspector.getByText('Attempts in this run', { exact: true })).toBeVisible()
    await expect(inspector.getByText('Attempt 1', { exact: true })).toBeVisible()
    await expect(inspector.getByText('Attempt 2', { exact: true })).toBeVisible()
    await expect(inspector.getByText('overloaded_error', { exact: true }).first()).toBeVisible()
    await expect(inspector.getByRole('button', { name: 'Open interaction', exact: true })).toHaveCount(0)
    await expect(inspector.getByRole('button', { name: 'Debug bundle', exact: true })).toBeVisible()
  })

  test('a long upstream error list scrolls inside its own table viewport', async ({ page }) => {
    await installObservationFixture(page)
    const items = Array.from({ length: 60 }, (_, index) => ({
      id: `attempt-${index}`,
      run_id: `run-${index}`,
      interaction_id: null,
      root_id: null,
      request_id: `req-${index}`,
      backend_kind: 'provider',
      started_at: startedAt + index * 1_000,
      duration_ms: 500 + index,
      provider_id: null,
      provider_name: 'Ember Provider',
      upstream_model: 'ember-upstream-v1',
      model: 'ember-route',
      model_display_name: 'Ember Pro',
      api_key_id: null,
      api_key_name: 'Ops key',
      client: null,
      error: {
        source: 'upstream',
        code: 'upstream_unavailable',
        message: `Upstream overloaded ${index}`,
        status_code: 529,
        upstream_code: 'overloaded_error',
      },
      outcome: 'caused_failure',
      debug_status: 'none',
      observation_gap: false,
    }))
    const cursors: string[] = []
    await page.route('**/api/v1/observations/upstream-errors**', async (route) => {
      const cursor = new URL(route.request().url()).searchParams.get('cursor')
      if (!cursor) {
        await route.fulfill({ json: { data: { items, total: 1234, next_cursor: 'more', snapshot_sequence: 10 } } })
        return
      }
      cursors.push(cursor)
      if (cursors.length === 1) {
        await route.fulfill({ status: 503, json: { error: 'unavailable' } })
        return
      }
      const next = cursors.length === 2 ? cursor : cursor === 'more' ? 'last' : null
      const row = { ...items[0], id: `page-${cursor}` }
      await route.fulfill({ json: { data: { items: [row], total: 62, next_cursor: next, snapshot_sequence: 10 } } })
    })
    await page.goto('/logs')
    const tab = page.getByRole('tab', { name: 'Upstream Errors', exact: true })
    await tab.click()
    await expect(tab).toHaveAccessibleDescription('1,234')
    await expect(page.getByText('Showing 60 / 1,234', { exact: true })).toBeInViewport()
    const table = page.getByRole('table', { name: 'Upstream Errors', exact: true })
    await expect(table.getByRole('row')).toHaveCount(items.length + 1)

    // 表格自带的滚动容器必须被限制在工作区高度内；否则内容被外层 overflow:hidden 截断，滚轮无效。
    const scroller = await table.evaluateHandle((element) => {
      for (let node = element.parentElement; node; node = node.parentElement) {
        const { overflowY } = getComputedStyle(node)
        if ((overflowY === 'auto' || overflowY === 'scroll') && node.scrollHeight > node.clientHeight) return node
      }
      return null
    })
    expect(await scroller.evaluate((node) => node !== null)).toBe(true)
    await table.getByRole('row').nth(1).hover()
    await page.mouse.wheel(0, 600)
    await expect.poll(() => scroller.evaluate((node) => (node as HTMLElement).scrollTop)).toBeGreaterThan(0)
    await scrollListToBottom(table)
    const retry = page.getByRole('button', { name: 'Retry', exact: true })
    for (const attempt of [1, 2]) {
      await expect(page.getByRole('alert').filter({ hasText: 'Couldn’t load more records.' })).toBeVisible()
      await expect(retry).toBeInViewport()
      await expect(table.getByRole('row')).toHaveCount(items.length + 1)
      expect(cursors).toHaveLength(attempt)
      await retry.click()
      await expect.poll(() => cursors.length).toBeGreaterThan(attempt)
    }
    await expect(page.getByText('All 62 shown', { exact: true })).toBeVisible()
    expect(cursors).toEqual(['more', 'more', 'more', 'last'])
    await expect(retry).toHaveCount(0)
  })

  test('inspects platform errors alongside the results and adapts to a mobile list', async ({ page }) => {
    await installObservationFixture(page)
    const pinnedAt = startedAt + 5_000
    const summary = {
      id: 'op-mcp-001',
      trace_id: 'trace',
      occurred_at: startedAt,
      promotion_reason: 'error',
      debug_status: 'complete',
      linked_run_id: null,
      domain: 'mcp',
      subject_id: 'web_search',
      subject_name: 'web_search',
      pinned_at: pinnedAt,
      error_code: 'mcp_tool_returned_error',
      http_status: 502,
      message: 'upstream MCP search failed',
      error_fingerprint: 'a'.repeat(64),
      bytes_written: 4096,
    }
    const queries: URLSearchParams[] = []
    await page.route('**/api/v1/observations/platform-errors**', async (route) => {
      const url = new URL(route.request().url())
      if (url.pathname.endsWith('/op-mcp-001')) {
        await route.fulfill({
          json: {
            data: {
              summary,
              error_chain: [
                {
                  layer: 'platform',
                  component: 'mcp',
                  code: 'mcp_tool_returned_error',
                  kind: 'mcp',
                  retryable: false,
                  http_status: 502,
                  message: 'upstream MCP search failed',
                },
              ],
              checkpoints: [{ checkpoint: 'platform_step', step: 'mcp_call_tool', outcome: 'dispatched' }],
              runtime_snapshot: { stravia_version: '0.7.11', os: 'linux', arch: 'x86_64' },
              error_fingerprint: summary.error_fingerprint,
              linked_run_id: null,
              trace: {
                trace_id: 'trace',
                enabled: true,
                status: 'complete',
                bytes_written: 4096,
                event_count: 1,
                reasons: [],
              },
              tracing_window: [],
            },
          },
        })
        return
      }
      queries.push(url.searchParams)
      const items = url.searchParams.get('domain') === 'provider_allowance' ? [] : [summary]
      await route.fulfill({ json: { data: { items, total: items.length, next_cursor: null } } })
    })

    await page.goto('/logs?tab=platform-errors&domain=mcp&subject_id=web_search')
    const table = page.getByRole('table', { name: 'Platform errors', exact: true })
    await expect(table).toBeVisible()
    await expect(table.getByRole('columnheader')).toHaveText(['Saved at', 'Operation', 'Subject', 'Summary'])
    await expect(table).toContainText('web_search')
    await expect(table).toContainText('upstream MCP search failed')
    const platformTab = page.getByRole('tab', { name: 'Platform errors', exact: true })
    await expect(platformTab).toHaveAccessibleDescription('1')
    await expect(page.getByRole('status').filter({ hasText: 'All 1 shown' })).toBeVisible()
    expect(queries[0].get('domain')).toBe('mcp')
    expect(queries[0].get('subject_id')).toBe('web_search')

    // 深链接带入的操作域和主体仅在应用后才改变列表；清空后恢复所有平台错误。
    await page.getByRole('button', { name: /Filters.*2/ }).click()
    await page.getByRole('button', { name: 'Clear subject filter' }).click()
    await page.getByLabel('Operation', { exact: true }).click()
    await page.getByRole('option', { name: 'Allowance sampling' }).click()
    expect(queries).toHaveLength(1)
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect(page.getByText('No platform errors', { exact: true })).toBeVisible()
    await expect(platformTab.locator('[data-slot="badge"]')).toHaveCount(0)
    await expect(page.getByRole('status').filter({ hasText: /^(All |Showing )/ })).toHaveCount(0)
    await expect.poll(() => queries.at(-1)?.get('domain')).toBe('provider_allowance')
    expect(queries.at(-1)?.has('subject_id')).toBe(false)
    await page.getByRole('button', { name: /Filters.*1/ }).click()
    await page.getByRole('button', { name: 'Clear filters' }).click()
    await page.getByRole('button', { name: 'Apply filters' }).click()
    await expect(table).toBeVisible()
    expect(queries.at(-1)?.has('domain')).toBe(false)

    await table.getByRole('button', { name: logTime(pinnedAt), exact: true }).click()
    const details = page.getByRole('complementary', { name: 'Observation details' })
    await expect(details.getByText('op-mcp-001', { exact: true })).toBeVisible()
    await expect(page.getByRole('list', { name: 'Platform errors', exact: true })).toContainText('web_search')
    await expect(details.getByText('mcp_tool_returned_error').first()).toBeVisible()

    // 窄屏切换到移动端列表
    await page.keyboard.press('Escape')
    await page.setViewportSize({ width: 500, height: 844 })
    const mobileList = page.getByRole('list', { name: 'Platform errors', exact: true })
    await expect(mobileList).toBeVisible()
    await expect(mobileList).toContainText('upstream MCP search failed')
  })

  test('platform pagination updates the total and fullscreen refresh preserves the historical range', async ({
    page,
  }) => {
    await installObservationFixture(page)
    const requests: URL[] = []
    const refreshedPage = Promise.withResolvers<void>()
    let refreshing = false
    await page.route('**/api/v1/observations/platform-errors**', async (route) => {
      const url = new URL(route.request().url())
      requests.push(url)
      const more = url.searchParams.has('cursor')
      if (more && refreshing) await refreshedPage.promise
      const items = [
        {
          id: more ? 'second' : 'first',
          trace_id: 'trace',
          occurred_at: startedAt,
          promotion_reason: 'error',
          debug_status: 'complete',
          linked_run_id: null,
          http_status: null,
          subject_name: null,
          error_fingerprint: null,
          error_code: null,
          domain: 'mcp',
          subject_id: 'web_search',
          pinned_at: Number(url.searchParams.get('start_at')) + (more ? 1000 : 2000),
          message: more ? 'earlier failure' : 'latest failure',
          bytes_written: 4096,
        },
      ]
      await route.fulfill({ json: { data: { items, total: more ? 2 : 3, next_cursor: more ? null : 'first' } } })
    })
    await page.goto('/logs?tab=platform-errors')
    await expect(page.getByRole('table', { name: 'Platform errors' })).toContainText('latest failure')
    await expect(page.getByText('All 2 shown', { exact: true })).toBeVisible()
    await page.route('**/api/v1/auth/state', (route) => route.fulfill({ status: 503 }), { times: 1 })
    await page.route('**/api/v1/observations/platform-errors**', (route) => route.fulfill({ status: 401 }), {
      times: 1,
    })
    await page.getByRole('button', { name: 'Older', exact: true }).click()
    await expect(page.getByText('Authentication required.', { exact: true })).toBeVisible()
    await page.getByRole('button', { name: 'Retry', exact: true }).click()
    await expect.poll(() => requests.at(-1)?.searchParams.has('end_at')).toBe(true)
    await expect(page.getByRole('button', { name: 'Load more', exact: true })).toHaveCount(0)
    await expect(page.getByRole('table', { name: 'Platform errors' })).toContainText('earlier failure')
    await expect(page.getByRole('status').filter({ hasText: 'All 2 shown' })).toBeVisible()
    const range = requests.at(-1)!.searchParams
    await page.getByRole('button', { name: 'Enter fullscreen' }).click()
    await page.getByRole('button', { name: 'More actions' }).click()
    refreshing = true
    const index = requests.length
    await page.getByRole('menuitem', { name: 'Refresh platform errors' }).click()
    try {
      await expect(page.getByRole('status').filter({ hasText: 'Showing 1 / 3' })).toBeVisible()
      await expect(page.getByText('Loading more…', { exact: true })).toBeVisible()
      const refreshed = requests[index].searchParams
      expect(refreshed.has('cursor')).toBe(false)
      expect(refreshed.get('start_at')).toBe(range.get('start_at'))
      expect(refreshed.get('end_at')).toBe(range.get('end_at'))
    } finally {
      refreshedPage.resolve()
    }
    await expect(page.getByText('All 2 shown', { exact: true })).toBeVisible()
  })

  test('platform errors stay stable across live clock ticks, refresh without flashing skeletons, and track window changes', async ({
    page,
  }) => {
    await installObservationFixture(page)
    await page.clock.pauseAt(startedAt + 300_000)

    const initialPinnedAt = startedAt + 10_000
    const initialSummary = {
      id: 'op-live-001',
      trace_id: 'trace',
      occurred_at: startedAt,
      promotion_reason: 'error',
      debug_status: 'complete',
      linked_run_id: null,
      domain: 'provider_allowance',
      subject_id: 'grok-1',
      subject_name: 'xAI Grok',
      pinned_at: initialPinnedAt,
      error_code: 'InvalidResponse',
      http_status: null,
      message: 'unsupported allowance kind `plan`',
      error_fingerprint: 'b'.repeat(64),
      bytes_written: 4403,
    }
    let items = [initialSummary]
    const requests: URL[] = []
    let releaseNext: (() => void) | undefined
    let holdNext = false

    await page.route('**/api/v1/observations/platform-errors**', async (route) => {
      const url = new URL(route.request().url())
      requests.push(url)
      if (holdNext) {
        holdNext = false
        const gate = Promise.withResolvers<void>()
        releaseNext = gate.resolve
        await gate.promise
      }
      const startParam = url.searchParams.get('start_at')
      const endParam = url.searchParams.get('end_at')
      const startMs = startParam ? Number(startParam) : null
      const endMs = endParam ? Number(endParam) : null
      const filtered = items.filter((item) => {
        if (startMs !== null && item.pinned_at < startMs) return false
        if (endMs !== null && item.pinned_at >= endMs) return false
        return true
      })
      await route.fulfill({ json: { data: { items: filtered, total: filtered.length, next_cursor: null } } })
    })

    await page.goto('/admin/settings?view=advanced')
    await page.getByRole('region', { name: 'Diagnostics' }).getByRole('link', { name: 'Platform errors' }).click()
    // SvelteKit waits for the next animation frame before following an internal link.
    await page.clock.runFor(100)
    await expect(page).toHaveURL(/\/admin\/logs\?tab=platform-errors$/)
    const table = page.getByRole('table', { name: 'Platform errors', exact: true })
    const loadingSkeleton = page.getByLabel('Loading platform errors…', { exact: true })
    await expect(table).toBeVisible()
    await expect(table).toContainText('unsupported allowance kind `plan`')
    expect(requests).toHaveLength(1)

    // 实时模式每 1 秒推进时钟时，不得重新请求或闪现骨架屏。
    const rangeButton = page.getByRole('button', { name: /^Choose date and time range:/ })
    const beforeRangeText = await rangeButton.textContent()
    for (let tick = 0; tick < 3; tick++) {
      await page.clock.runFor(1_000)
      await expect(loadingSkeleton).toHaveCount(0)
      await expect(table).toBeVisible()
    }
    expect(await rangeButton.textContent()).not.toBe(beforeRangeText)
    expect(requests).toHaveLength(1)
    expect(requests[0].searchParams.get('end_at')).toBeNull()

    // 工具栏刷新锚点在实时模式下应静默刷新（保留列表、不闪骨架屏）并带出新增错误。
    const freshPinnedAt = startedAt + 302_500
    items = [
      { ...initialSummary, id: 'op-live-002', pinned_at: freshPinnedAt, message: 'fresh allowance sampling error' },
      initialSummary,
    ]
    holdNext = true
    await page.getByRole('button', { name: 'Refresh and pin the latest time range', exact: true }).click()
    await expect.poll(() => requests.length).toBe(2)
    await expect(loadingSkeleton).toHaveCount(0)
    await expect(table).toBeVisible()
    releaseNext?.()
    await expect(table).toContainText('fresh allowance sampling error')

    // 当已展示条目滑出实时窗口左边界时，仅在过期后静默重查一次且不闪骨架屏。
    holdNext = true
    await page.clock.setSystemTime(initialPinnedAt + 600_000 + 1_000)
    await page.clock.runFor(1_000)
    await expect.poll(() => requests.length).toBe(3)
    await expect(loadingSkeleton).toHaveCount(0)
    await expect(table).toBeVisible()
    releaseNext?.()
    await expect(table).not.toContainText('unsupported allowance kind `plan`')
    await expect(table).toContainText('fresh allowance sampling error')

    // 切到历史窗口应携带固定 start_at / end_at；再切回实时窗口应恢复实时模式。
    await page.getByRole('button', { name: 'Older', exact: true }).click()
    await expect.poll(() => requests.length).toBe(4)
    expect(requests[3].searchParams.get('start_at')).not.toBeNull()
    expect(requests[3].searchParams.get('end_at')).not.toBeNull()

    // 离开平台错误页签后，更改预设窗口不应在后台继续查询平台错误；切回后才按新窗口查询。
    await page.getByRole('button', { name: 'Newer', exact: true }).click()
    await expect.poll(() => requests.length).toBe(5)
    await page.getByRole('tab', { name: 'Interaction Chains', exact: true }).click()
    await page.clock.runFor(2_000)
    await page.getByRole('button', { name: 'Older', exact: true }).click()
    await page.clock.runFor(1_000)
    expect(requests).toHaveLength(5)

    await page.getByRole('tab', { name: 'Platform errors', exact: true }).click()
    await expect.poll(() => requests.length).toBe(6)
    await page.clock.resume()
  })
})
