import { computeTps, formatDuration, formatList, formatTime } from '#lib/format.js'
import type { DiagnosticMode } from '#lib/observation-diagnostic-mode.js'
import { diagnosticProviderName, observationEventSummary } from '#lib/observation-event-summary.js'
import { clientErrorTitle } from '#lib/observation-labels.js'
import { payloadCount, payloadRecord, payloadString } from '#lib/observation-payload.js'
import { resolveExecutionBackend } from '#lib/observation-worker.js'
import * as m from '#lib/paraglide/messages.js'
import type { ClientErrorDetail, InteractionDetail, ObservationEvent, RunDetail } from '#lib/types/observation.js'

export type StreamItem =
  | { type: 'event'; event: TimelineEvent }
  | { type: 'tools'; name: string | null; events: TimelineEvent[] }
  | { type: 'transition'; events: TimelineEvent[] }
  | { type: 'process'; events: TimelineEvent[] }

export interface ObservationTimeline {
  title: string
  orderedRuns: RunDetail[]
  /** 已加载事件页覆盖的 Run；更早事件未加载时，排在最早已加载 Run 之前的 Run 暂不展示。 */
  visibleRuns: RunDetail[]
  runIndex: Map<string, number>
  timelines: Map<string, TimelineEvent[]>
  streams: Map<string, StreamItem[]>
  metrics: Map<string, RunMetrics>
  failureItems: StreamItem[]
  offsetLabel(at: number): string
  gapLabel(previous: RunDetail, next: RunDetail): string | null
}

const TURN_ATTEMPT_FIELDS = ['attempt', 'attempt_at', 'usage']

/**
 * 时间线上的一行。合并事件展开出的行带 `stored`：原始存储事件（合并字段完整），
 * 原始详情面板展示它而不是展开后的投影；`attempt` 标记由合并字段拆出的尝试行，
 * 它与所属轮次行共用 sequence，不对应独立存储的事件。
 */
export interface TimelineEvent extends ObservationEvent {
  stored?: ObservationEvent
  attempt?: true
}

/**
 * 首个 Target attempt 的开始并入 `model_turn_started`，最后一个 attempt 的结束与用量并入
 * `model_turn_finished`。时间线仍按「轮次行 + 尝试行」展示：把合并字段拆回与分行时相同的
 * `target_attempt_started` / `target_attempt_finished` 行（沿用所属事件的 sequence，以 kind 区分），
 * 摘要与 Run 指标因此只需理解一种尝试形态。
 */
export function expandAttemptRows(events: readonly ObservationEvent[]): TimelineEvent[] {
  return events.flatMap((event): TimelineEvent[] => {
    if (event.kind !== 'model_turn_started' && event.kind !== 'model_turn_finished') return [event]
    const payload = payloadRecord(event.payload)
    const attempt = payloadRecord(payload.attempt)
    if (Object.keys(attempt).length === 0) return [event]
    const started = event.kind === 'model_turn_started'
    const kind = started ? 'target_attempt_started' : 'target_attempt_finished'
    const turn: TimelineEvent = {
      ...event,
      payload: Object.fromEntries(Object.entries(payload).filter(([key]) => !TURN_ATTEMPT_FIELDS.includes(key))),
      stored: event,
    }
    const row: TimelineEvent = {
      ...event,
      kind,
      occurred_at: payloadCount(payload.attempt_at) ? payload.attempt_at : event.occurred_at,
      payload: { ...attempt, kind },
      stored: event,
      attempt: true,
    }
    return started ? [turn, row] : [row, turn]
  })
}

/** 同一 sequence 可展开为多行；行标识需带上 kind。 */
export function eventKey(event: ObservationEvent): string {
  return `${event.sequence}:${event.kind}`
}

function orderedEvents(events: readonly ObservationEvent[]): TimelineEvent[] {
  // 因果子树会把晚发生的完成事件提前；阅读时间线按时间排序，原始关联仍保留在 payload。
  return expandAttemptRows(events).toSorted((a, b) => a.occurred_at - b.occurred_at || a.sequence - b.sequence)
}

function toolName(event: ObservationEvent): string | null {
  if (event.kind !== 'client_tool_handoff') return null
  const name = payloadString(payloadRecord(event.payload).name)
  return name?.trim() ? name : null
}

// 过程层事件：诊断关联、捕获与按项收口的内容记录不承载主流程叙事；带成败或警告语义时仍留在主干。
const PROCESS_KINDS: Record<string, true> = {
  retained_tail_associated: true,
  native_compaction_associated: true,
  user_input_recorded: true,
  credential_mappings_created: true,
  credential_mappings_reused: true,
  checkpoint: true,
  wire: true,
  client_visible_content: true,
  model_thinking: true,
}

function isTransition(event: TimelineEvent): boolean {
  const payload = payloadRecord(event.payload)
  if (
    payload.error ||
    payload.error_code ||
    payload.warning ||
    payload.retry ||
    (payload.status && payload.status !== 'completed')
  )
    return false
  return (
    event.kind === 'run_admitted' ||
    event.kind === 'model_turn_started' ||
    (event.kind === 'model_turn_finished' && payload.status === 'completed')
  )
}

function streamItems(events: readonly TimelineEvent[], mode?: DiagnosticMode): StreamItem[] {
  if (mode === 'professional') return events.map((event) => ({ type: 'event', event }))
  const items: StreamItem[] = []
  for (const event of events) {
    const process = event.kind in PROCESS_KINDS && observationEventSummary(event).tone === 'neutral'
    const name = toolName(event)
    const previous = items.at(-1)
    if (mode === 'simple' && isTransition(event)) {
      if (previous?.type === 'transition') previous.events.push(event)
      else items.push({ type: 'transition', events: [event] })
    } else if (process) {
      if (previous?.type === 'process') previous.events.push(event)
      else items.push({ type: 'process', events: [event] })
    } else if (name !== null) {
      if (previous?.type === 'tools' && previous.name === name) previous.events.push(event)
      else items.push({ type: 'tools', name, events: [event] })
    } else {
      items.push({ type: 'event', event })
    }
  }
  return items
}

/** 上游错误详情的事件没有 Run 归属；按与失败详情相同的顺序和分组规则拍平。 */
export function deriveEventItems(events: readonly ObservationEvent[]): StreamItem[] {
  return streamItems(orderedEvents(events))
}

export function itemEvents(item: StreamItem): TimelineEvent[] {
  return item.type === 'event' ? [item.event] : item.events
}

export function itemKey(item: StreamItem): string {
  return eventKey(itemEvents(item)[0])
}

// 相邻请求之间的等待是一等事实：小于后端 rapid_continuation 窗口（2s）的间隔属于流水线噪声。
const GAP_MIN_MS = 2_000

// 同种过程事件合并为「标题 × N」，混合过程事件显示计数并附种类名帮助扫描。
export function processGroup(events: readonly ObservationEvent[]): { label: string; titles: string | null } {
  const titles = [...new Set(events.map((event) => observationEventSummary(event).title))]
  if (titles.length === 1) {
    return { label: m.observation_event_group({ title: titles[0], count: events.length }), titles: null }
  }
  return {
    label: m.observation_process_events({ count: events.length }),
    titles: titles.length <= 3 ? formatList(titles) : `${formatList(titles.slice(0, 3))}…`,
  }
}

export interface RunUpstream {
  model: string
  provider: string | null
  isWorker?: true
}

export interface RunMetrics {
  /** 仅完整、成功且无重试的单次尝试可沿用 Run 摘要。 */
  singleAttemptId: string | null
  upstream: RunUpstream[]
  durationMs: number | null
  firstTokenMs: number | null
  tps: number | null
}

/**
 * Run 摘要描述实际产出结果的上游尝试：有已完成尝试时取全部已完成尝试（平台工具循环会有多个模型轮次），
 * 否则取最近一次开始的尝试，避免回退前失败的尝试冒充服务方。同一尝试的修订完成事件以最后一条为准。
 * 首字取第一个服务尝试；速度使用 Run 已确认输出和从接收到交付结束的完整生命周期，
 * 包含重试、回退和平台工具耗时，不受尝试修订事件的记录时间影响。
 */
export function runMetrics(run: RunDetail): RunMetrics {
  const started = new Map<string, RunUpstream>()
  const finished = new Map<string, Record<string, unknown>>()
  let lastStarted: string | null = null
  let attemptRows = 0
  for (const event of expandAttemptRows(run.events)) {
    if (event.kind === 'target_attempt_started' || event.kind === 'target_attempt_finished') attemptRows++
    const payload = payloadRecord(event.payload)
    const id = payloadString(payload.attempt_id)
    if (!id) continue
    if (event.kind === 'target_attempt_started') {
      const model = payloadString(payload.upstream_model)?.trim()
      if (model) {
        const backend = resolveExecutionBackend({
          backend_kind: payloadString(payload.backend_kind),
          provider_id: payloadString(payload.provider_id),
          provider_name: payloadString(payload.provider_name),
          worker_id: payloadString(payload.worker_id),
          worker_name: payloadString(payload.worker_name),
          engine_id: payloadString(payload.engine_id),
        })
        if (backend.isWorker) {
          started.set(id, { model, provider: backend.label === '—' ? null : backend.label, isWorker: true })
        } else {
          started.set(id, { model, provider: diagnosticProviderName(payloadString(payload.provider_name) ?? null) })
        }
      }
      lastStarted = id
    } else if (event.kind === 'target_attempt_finished') {
      finished.set(id, payload)
    }
  }
  const completed = [...finished].filter(([, payload]) => payload.status === 'completed').map(([id]) => id)
  const serving = completed.length ? completed : lastStarted ? [lastStarted] : [...finished.keys()].slice(-1)

  const upstream = new Map<string, RunUpstream>()
  let firstTokenMs: number | null = null
  for (const id of serving) {
    const target = started.get(id)
    if (target) upstream.set(`${target.model}\u0000${target.provider ?? ''}`, target)
    const payload = finished.get(id)
    if (!payload) continue
    if (firstTokenMs === null && payloadCount(payload.first_token_ms)) firstTokenMs = payload.first_token_ms
  }
  const endAt =
    run.status === 'running'
      ? null
      : (run.delivery_completed_at ?? (run.status !== 'completed' ? run.finished_at : null))
  const durationMs = endAt == null ? null : endAt - run.started_at
  return {
    singleAttemptId:
      attemptRows === 2 &&
      lastStarted &&
      completed[0] === lastStarted &&
      started.has(lastStarted) &&
      (run.usage.coverage?.attempt_count ?? 1) === 1 &&
      run.trace?.status !== 'partial'
        ? lastStarted
        : null,
    upstream: [...upstream.values()],
    durationMs,
    firstTokenMs,
    tps: computeTps({
      output_tokens: (run.usage.coverage?.missing_output_tokens ?? 0) > 0 ? null : run.usage.output_tokens,
      duration_ms: durationMs,
    }),
  }
}

export function deriveTimeline(
  interaction: InteractionDetail | undefined,
  failure: ClientErrorDetail | undefined,
  mode?: DiagnosticMode,
): ObservationTimeline {
  const orderedRuns = [...(interaction?.runs ?? [])].sort((a, b) => a.started_at - b.started_at)
  // Run 的父子关系表达续接与因果，不是包含：续接链按时间拍平展示，父 Run 仅以编号引用。
  const runIndex = new Map(orderedRuns.map((run, index) => [run.id, index + 1]))
  // 详情只带最新一页事件：更早的 Run 事件尚未加载而非不存在，展示成空 Run 会被误读为没有事件。
  const firstLoaded =
    interaction?.older_events_cursor == null ? 0 : orderedRuns.findIndex((run) => run.events.length > 0)
  const visibleRuns = firstLoaded > 0 ? orderedRuns.slice(firstLoaded) : orderedRuns

  const title = interaction
    ? orderedRuns.at(-1)?.model_display_name?.trim() ||
      orderedRuns.at(-1)?.route_id ||
      interaction.interaction.first_model_display_name?.trim() ||
      interaction.interaction.first_route_id
    : failure
      ? clientErrorTitle(failure.request.type)
      : m.observation_details()

  const timelines = new Map(orderedRuns.map((run) => [run.id, orderedEvents(run.events)]))
  const streams = new Map(orderedRuns.map((run) => [run.id, streamItems(timelines.get(run.id) ?? [], mode)]))
  const metrics = new Map(orderedRuns.map((run) => [run.id, runMetrics(run)]))
  const failureItems = failure ? streamItems(orderedEvents(failure.events)) : []

  const baseTime = interaction?.interaction.started_at ?? failure?.request.started_at ?? null

  function offsetLabel(at: number): string {
    if (baseTime == null) return formatTime(at)
    const delta = at - baseTime
    let display = formatDuration(Math.abs(delta))
    if (mode) display = `${(Math.abs(delta) / 1000).toFixed(2)} s`
    return `${delta >= 0 ? '+' : '−'}${display}`
  }

  function runEndAt(run: RunDetail): number {
    const duration = metrics.get(run.id)?.durationMs
    if (duration != null) return run.started_at + duration
    if (run.finished_at != null) return run.finished_at
    return timelines.get(run.id)?.at(-1)?.occurred_at ?? run.started_at
  }

  function lastHandoffTool(run: RunDetail): string | null {
    const events = timelines.get(run.id) ?? []
    for (let i = events.length - 1; i >= 0; i--) {
      if (events[i].kind === 'client_tool_handoff') {
        const name = toolName(events[i])
        if (name) return name
      }
    }
    return null
  }

  function gapLabel(previous: RunDetail, next: RunDetail): string | null {
    const gap = next.started_at - runEndAt(previous)
    if (gap < GAP_MIN_MS) return null
    const tool = lastHandoffTool(previous)
    const duration = formatDuration(gap)
    return tool ? m.observation_gap_tool({ tool, duration }) : m.observation_gap_idle({ duration })
  }

  return { title, orderedRuns, visibleRuns, runIndex, timelines, streams, metrics, failureItems, offsetLabel, gapLabel }
}
