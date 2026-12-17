import { payloadRecord, payloadString } from './observation-payload'
import type { InteractionDetail, LiveContentBlock, ObservationOutputPreview, RunDetail } from './types/observation'
import { boundedTail } from './bounded-text'
import { observationConversationActivities, type ObservationActivity } from './observation-activities'

export type ObservationConversationBlock =
  | { kind: 'text'; id: string; text: string; live: boolean; at: number; sequence?: number; receiveOrder?: number }
  | ObservationActivity

function hasVisibleText(text: string): boolean {
  return text.replace(/<!--[\s\S]*?(?:-->|$)/g, '').trim().length > 0
}

/** 正文与活动共享首次接收顺序；旧记录仅保留已知的落盘顺序，不重建未知到达时间。 */
export function observationConversationBlocks(
  detail: InteractionDetail,
  blocks: LiveContentBlock[] = [],
  activities = observationConversationActivities(detail, blocks),
): Map<string, ObservationConversationBlock[]> {
  const output = new Map<string, ObservationConversationBlock[]>()
  const committed = new Set<string>()
  const append = (runId: string, block: ObservationConversationBlock) => {
    const key = `assistant:${runId}`
    const items = output.get(key) ?? []
    if (!output.has(key)) output.set(key, items)
    items.push(block)
  }
  // 工具调用与其结果是同一块：结果内联在调用里，状态随结果到达原地更新，不另起结果块。
  for (const [key, value] of activities) {
    const runId = key.slice('assistant:'.length)
    for (const activity of value) append(runId, activity)
  }
  for (const run of detail.runs) {
    let legacy: Map<string, Array<{ sequence: number; at: number; text: string }>> | undefined
    for (const event of run.events) {
      if (event.run_id !== run.id || event.kind !== 'client_visible_content') continue
      const payload = payloadRecord(event.payload)
      const id = payloadString(payload.block_id)
      if (id) committed.add(id)
      const text = payloadString(payload.text) ?? ''
      if (!id) {
        // 旧物理封块不是语义 item；同一 scope 连续解析，避免切断表格、围栏和空白。
        const scope = JSON.stringify([payloadString(payload.model_turn_id), payloadString(payload.attempt_id)])
        legacy ??= new Map()
        const parts = legacy.get(scope) ?? []
        parts.push({ sequence: event.sequence, at: event.occurred_at, text })
        legacy.set(scope, parts)
        continue
      }
      if (!hasVisibleText(text)) continue
      append(run.id, {
        kind: 'text',
        id,
        text,
        live: false,
        at: typeof payload.first_received_at === 'number' ? payload.first_received_at : event.occurred_at,
        sequence: event.sequence,
        receiveOrder: typeof payload.receive_order === 'number' ? payload.receive_order : undefined,
      })
    }
    if (!legacy) continue
    for (const parts of legacy.values()) {
      parts.sort((a, b) => a.sequence - b.sequence)
      const text = parts.map((part) => part.text).join('')
      if (!hasVisibleText(text)) continue
      append(run.id, {
        kind: 'text',
        id: `legacy:${parts[0].sequence}`,
        text,
        live: false,
        at: parts[0].at,
        sequence: parts[0].sequence,
      })
    }
  }
  for (const block of blocks) {
    if (
      block.interaction_id !== detail.interaction.id ||
      block.kind !== 'client_visible_content_delta' ||
      committed.has(block.block_id) ||
      !hasVisibleText(block.text)
    )
      continue
    append(block.run_id, {
      kind: 'text',
      id: block.block_id,
      text: block.text,
      live: true,
      at: block.occurred_at,
      receiveOrder: block.receive_order,
    })
  }
  for (const items of output.values())
    items.sort((a, b) =>
      a.receiveOrder !== undefined && b.receiveOrder !== undefined
        ? a.receiveOrder - b.receiveOrder
        : a.sequence !== undefined && b.sequence !== undefined
          ? a.sequence - b.sequence
          : a.at - b.at,
    )
  return output
}

export interface ObservationChatMessage {
  id: string
  role: 'user' | 'assistant'
  /** 用户消息：该输入所属的 Run。凭据命中按 Run 的最新输入定位到这条消息。 */
  runId?: string
  text: string
  at: number
  model: string
  live: boolean
  unsaved: boolean
}

const committedText = new WeakMap<RunDetail, string>()
function runText(run: RunDetail): string {
  const cached = committedText.get(run)
  if (cached !== undefined) return cached
  // ADR-0062：client_visible_content 每个 Canonical Item 一行，text 已是条目完整正文。
  const text = run.events
    .filter((event) => event.kind === 'client_visible_content' && event.run_id === run.id)
    .toSorted((a, b) => a.sequence - b.sequence)
    .map((event) => payloadString(payloadRecord(event.payload).text) ?? '')
    .join('')
  committedText.set(run, text)
  return text
}

function runInputText(run: RunDetail): string | undefined {
  const payload = run.events.find((event) => event.kind === 'user_input_recorded' && event.run_id === run.id)?.payload
  return payloadString(payloadRecord(payload).text)
}

/** 画布只取得选中输出的有界尾部，不复制累计详情全文，也不包含 Thinking。 */
export function observationOutputPreview(
  detail: InteractionDetail,
  blocks: LiveContentBlock[],
): ObservationOutputPreview | undefined {
  const runs = detail.runs.toSorted((a, b) => a.started_at - b.started_at)
  const committed = new Set(
    runs.flatMap((run) =>
      run.events
        .filter((event) => event.kind === 'client_visible_content')
        .map((event) => payloadString(payloadRecord(event.payload).block_id)),
    ),
  )
  const visible = blocks.filter(
    (block) =>
      block.interaction_id === detail.interaction.id &&
      block.kind === 'client_visible_content_delta' &&
      !committed.has(block.block_id),
  )
  const limit = 4096
  let tail = ''
  let length = 0
  const append = (text: string) => {
    length += text.length
    // 新片段本身已超限，裁掉的部分不能用上一片段补齐。
    tail = boundedTail(text.length > limit ? text : tail + text, limit)
  }
  for (const run of runs) {
    const text = runText(run)
    if (length && text) append('\n\n')
    if (text) append(text)
    for (const block of visible.filter((block) => block.run_id === run.id)) {
      append(block.text)
    }
  }
  for (const block of visible.filter((block) => !runs.some((run) => run.id === block.run_id))) {
    append(block.text)
  }
  return length ? { text: tail, start: length - tail.length } : undefined
}

export function observationConversationMessages(
  detail: InteractionDetail,
  blocks: LiveContentBlock[] = [],
  previous: ObservationChatMessage[] = [],
): ObservationChatMessage[] {
  const interaction = detail.interaction
  const model = interaction.first_model_display_name?.trim() || interaction.first_route_id
  const runs = detail.runs.toSorted((a, b) => a.started_at - b.started_at)
  const firstInput = runs[0] && runInputText(runs[0])
  // 更早的事件尚未读完时，初始输入夹在未读区间之前：显示它会让它紧贴最新一页，仿佛两者相邻。
  const messages: ObservationChatMessage[] =
    detail.older_events_cursor !== null
      ? []
      : [
          {
            id: `user:${interaction.id}`,
            role: 'user',
            runId: runs[0]?.id,
            text: detail.input_text || firstInput || '',
            at: interaction.started_at,
            model: '',
            live: false,
            unsaved: false,
          },
        ]
  const pendingBlocks = blocks.filter((block) => block.interaction_id === interaction.id)
  const visible = pendingBlocks.filter((block) => block.kind === 'client_visible_content_delta')
  for (const [index, run] of runs.entries()) {
    const input = index === 0 ? firstInput : runInputText(run)
    if (index > 0 && input !== undefined)
      messages.push({
        id: `user:${run.id}`,
        role: 'user',
        runId: run.id,
        text: input,
        at: run.started_at,
        model: '',
        live: false,
        unsaved: false,
      })
    const committed = new Set(
      run.events
        .filter((event) => event.kind === 'client_visible_content' || event.kind === 'model_thinking')
        .map((event) => payloadString(payloadRecord(event.payload).block_id)),
    )
    const pending = visible.filter((block) => block.run_id === run.id && !committed.has(block.block_id))
    messages.push({
      id: `assistant:${run.id}`,
      role: 'assistant',
      text: runText(run) + pending.map((block) => block.text).join(''),
      at: run.started_at,
      model: run.model_display_name?.trim() || run.route_id,
      live: run.status === 'running',
      unsaved: pendingBlocks.some((block) => block.run_id === run.id && !committed.has(block.block_id)),
    })
  }
  // A new run can stream before its durable metadata is fetched. Its stable run key survives that fetch.
  for (const runId of new Set(
    pendingBlocks.filter((block) => !runs.some((run) => run.id === block.run_id)).map((block) => block.run_id),
  )) {
    const pending = visible.filter((block) => block.run_id === runId)
    messages.push({
      id: `assistant:${runId}`,
      role: 'assistant',
      text: pending.map((block) => block.text).join(''),
      at: pendingBlocks.find((block) => block.run_id === runId)!.occurred_at,
      model,
      live: true,
      unsaved: true,
    })
  }
  if (!messages.some((message) => message.role === 'assistant'))
    messages.push({
      id: `assistant:${interaction.id}`,
      role: 'assistant',
      text: '',
      at: interaction.started_at,
      model,
      live: interaction.status === 'running',
      unsaved: false,
    })
  const byId = new Map(previous.map((message) => [message.id, message]))
  return messages.map((message) => {
    const prior = byId.get(message.id)
    return prior &&
      prior.runId === message.runId &&
      prior.text === message.text &&
      prior.live === message.live &&
      prior.unsaved === message.unsaved &&
      prior.model === message.model &&
      prior.at === message.at
      ? prior
      : message
  })
}
