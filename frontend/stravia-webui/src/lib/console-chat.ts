import { apiKeyReadOnlyReason } from '#lib/connect.js'
import { createUuid } from '#lib/uuid.js'
import type {
  ConsoleApiKey,
  ConsoleAssistantMessage,
  ConsoleChatBlocker,
  ConsoleChatControllerOptions,
  ConsoleChatError,
  ConsoleChatPreferences,
  ConsoleChatSnapshot,
  ConsoleConversation,
  ConsoleGeneration,
  ConsoleImageAttachment,
  ConsoleMessage,
  ConsoleModel,
  ConsolePlatformActivityBlock,
  ConsolePlatformActivityResult,
  ConsolePlatformActivityStep,
  ConsoleReadOnlyReason,
  ConsoleResponse,
  ConsoleResponsesRequest,
  ConsoleResponsesEvent,
  ConsoleThinkingSelection,
  ConsoleTokenUsage,
  ConsoleOutputBlock,
} from '#lib/console-chat-types.js'
import type { ThinkingActivity } from '#lib/observation-activities.js'

/** 旧记录也从持久化的消息取时间；没有用户输入时按对话创建时间排列。 */
function lastUserInputAt(conversation: ConsoleConversation): string {
  return conversation.messages.findLast((message) => message.role === 'user')?.createdAt ?? conversation.createdAt
}

function inputTimestamp(value: string): number {
  const timestamp = Date.parse(value)
  return Number.isFinite(timestamp) ? timestamp : 0
}

function newestInputFirst(a: ConsoleConversation, b: ConsoleConversation): number {
  return inputTimestamp(b.updatedAt) - inputTimestamp(a.updatedAt) || b.id.localeCompare(a.id)
}

/** 隐藏普通 HTML 注释及尚未收完的流式注释；不解释 Core 私有历史语法。 */
export function consoleVisibleText(text: string): string {
  return text.replace(/<!--[\s\S]*?(?:-->|$)/g, '')
}

function record(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === 'object' ? (value as Record<string, unknown>) : null
}

function readableParts(value: unknown): string {
  if (typeof value === 'string') return value
  if (!Array.isArray(value)) return ''
  return value
    .map((part) => {
      const item = record(part)
      return typeof item?.text === 'string' ? item.text : typeof item?.refusal === 'string' ? item.refusal : ''
    })
    .join('')
}

export function consoleAssistantContent(message: ConsoleAssistantMessage): { text: string; thinking: string } {
  if (message.status === 'stopped' || message.status === 'failed') {
    return {
      text: consoleVisibleText(message.partialText ?? ''),
      thinking: consoleReasoningActivities(message)
        .map((activity) => activity.text)
        .join('\n\n'),
    }
  }
  let text = ''
  for (const output of message.outputItems) {
    const item = record(output)
    if (item?.type === 'message') text += readableParts(item.content)
  }
  return {
    text: consoleVisibleText(text),
    thinking: consoleReasoningActivities(message)
      .map((activity) => activity.text)
      .join('\n\n'),
  }
}

function hasVisibleThinkingText(activity: ThinkingActivity): boolean {
  return activity.text.trim().length > 0
}

function parsePlatformActivityResult(raw: unknown): ConsolePlatformActivityResult | undefined {
  const obj = record(raw)
  const tag = obj && typeof obj.kind === 'string' ? obj.kind : undefined
  if (!obj || !tag) return undefined
  if (tag === 'summary' && typeof obj.summary === 'string') {
    return { kind: 'summary', summary: obj.summary }
  }
  if (tag === 'web_search') {
    const sources = Array.isArray(obj.sources)
      ? obj.sources
          .map((source) => {
            const entry = record(source)
            if (!entry || typeof entry.url !== 'string') return null
            return {
              url: entry.url,
              ...(typeof entry.title === 'string' ? { title: entry.title } : {}),
              ...(typeof entry.page_age === 'string' ? { page_age: entry.page_age } : {}),
            }
          })
          .filter((entry): entry is NonNullable<typeof entry> => entry !== null)
      : []
    return {
      kind: 'web_search',
      ...(typeof obj.query === 'string' ? { query: obj.query } : {}),
      sources,
      ...(typeof obj.error_code === 'string' ? { error_code: obj.error_code } : {}),
    }
  }
  if (tag === 'web_fetch' && typeof obj.url === 'string') {
    return {
      kind: 'web_fetch',
      url: obj.url,
      ...(typeof obj.title === 'string' ? { title: obj.title } : {}),
      ...(typeof obj.summary === 'string' ? { summary: obj.summary } : {}),
      ...(typeof obj.error_code === 'string' ? { error_code: obj.error_code } : {}),
    }
  }
  return undefined
}

function parsePlatformActivityBlock(
  raw: unknown,
  id: string,
  at: number,
  live: boolean,
): ConsolePlatformActivityBlock | null {
  const obj = record(raw)
  if (!obj || typeof obj.tool_name !== 'string') return null
  const activityKind =
    obj.kind === 'web_search' || obj.kind === 'web_fetch' || obj.kind === 'media_generation' ? obj.kind : 'generic'
  const status = obj.status === 'completed' || obj.status === 'failed' ? obj.status : 'running'
  const steps: ConsolePlatformActivityStep[] = Array.isArray(obj.steps)
    ? obj.steps
        .map((step): ConsolePlatformActivityStep | null => {
          const entry = record(step)
          if (!entry || typeof entry.phase !== 'string') return null
          return { phase: entry.phase, ...(typeof entry.message === 'string' ? { message: entry.message } : {}) }
        })
        .filter((step): step is ConsolePlatformActivityStep => step !== null)
    : []
  const result = parsePlatformActivityResult(obj.result)
  return {
    kind: 'platform-activity',
    id,
    activityId: typeof obj.activity_id === 'string' ? obj.activity_id : id,
    toolName: obj.tool_name,
    activityKind,
    status,
    steps,
    ...(result ? { result } : {}),
    ...(typeof obj.elapsed_ms === 'number' ? { elapsedMs: obj.elapsed_ms } : {}),
    at,
    live,
  }
}

/** 输出项本身提供顺序；旧的中断检查点缺少交错依据，保持其已记录布局。 */
export function consoleAssistantBlocks(message: ConsoleAssistantMessage): ConsoleOutputBlock[] {
  if (message.status === 'stopped' || message.status === 'failed') {
    if (message.partialBlocks)
      return message.partialBlocks
        .map((block) =>
          block.kind === 'platform-activity'
            ? { ...block, live: false }
            : { ...block, text: consoleVisibleText(block.text) },
        )
        .filter((block) => block.kind === 'platform-activity' || block.text.trim())
    const text = consoleVisibleText(message.partialText ?? '')
    return [
      ...consoleReasoningActivities(message),
      ...(text.trim() ? [{ kind: 'text' as const, id: `${message.id}:text`, text }] : []),
    ]
  }
  return message.outputItems.flatMap((output, index): ConsoleOutputBlock[] => {
    const item = record(output)
    const id = typeof item?.id === 'string' ? item.id : `${message.id}:output:${index}`
    if (item?.type === 'reasoning') {
      const at = Date.parse(message.createdAt)
      const platformBlock = parsePlatformActivityBlock(item.stravia_activity, id, at, false)
      if (platformBlock) return [platformBlock]
      const text =
        consoleVisibleText(readableParts(item.summary)) ||
        consoleVisibleText(readableParts(item.content) || readableParts(item.text))
      return text.trim() ? [{ kind: 'thinking', id, at, text, live: false }] : []
    }
    const text = item?.type === 'message' ? consoleVisibleText(readableParts(item.content)) : ''
    return text.trim() ? [{ kind: 'text', id, text }] : []
  })
}

export function consoleReasoningActivities(message: ConsoleAssistantMessage): ThinkingActivity[] {
  if (message.status === 'stopped' || message.status === 'failed') {
    if (message.partialActivities)
      return message.partialActivities
        .map((activity) => ({ ...activity, text: consoleVisibleText(activity.text), live: false }))
        .filter(hasVisibleThinkingText)
    const text = consoleVisibleText(message.partialThinking ?? '')
    const activities: ThinkingActivity[] = [
      { kind: 'thinking', id: `${message.id}:reasoning`, at: Date.parse(message.createdAt), text, live: false },
    ]
    return activities.filter(hasVisibleThinkingText)
  }
  return message.outputItems
    .flatMap((output, index): ThinkingActivity[] => {
      const item = record(output)
      if (item?.type !== 'reasoning' || typeof record(item.stravia_activity)?.tool_name === 'string') return []
      const text =
        consoleVisibleText(readableParts(item.summary)) ||
        consoleVisibleText(readableParts(item.content) || readableParts(item.text))
      return [
        {
          kind: 'thinking',
          id: typeof item.id === 'string' ? item.id : `${message.id}:reasoning:${index}`,
          at: Date.parse(message.createdAt),
          text,
          live: false,
        },
      ]
    })
    .filter(hasVisibleThinkingText)
}

function replay(messages: ConsoleMessage[]): unknown[] {
  return messages.flatMap((message): unknown[] => {
    if (message.role === 'user')
      return [
        {
          role: 'user',
          content: message.images?.length
            ? [
                { type: 'input_text', text: message.text },
                ...message.images.map((image) => ({ type: 'input_image', image_url: image.dataUrl })),
              ]
            : message.text,
        },
      ]
    if (message.status === 'failed') return []
    if (message.status === 'stopped') {
      const text = consoleVisibleText(message.partialText ?? '')
      return text ? [{ role: 'assistant', content: text }] : []
    }
    return message.outputItems
  })
}

/**
 * 终态 usage 已由 Stravia 合计本轮全部内部模型请求（平台工具轮次），客户端不再累加。
 * 只保存已报告的分项；净输入需要总输入与缓存读取同时已知，缺失不补零。
 */
function tokenUsage(usage: ConsoleResponse['usage']): ConsoleTokenUsage | undefined {
  if (!usage) return undefined
  const count = (value: number | null | undefined) => (typeof value === 'number' ? value : undefined)
  const input = count(usage.input_tokens)
  const cacheRead = count(usage.input_tokens_details?.cached_tokens)
  const result: ConsoleTokenUsage = {
    inputTokens: input !== undefined && cacheRead !== undefined ? Math.max(input - cacheRead, 0) : undefined,
    outputTokens: count(usage.output_tokens),
    cacheReadTokens: cacheRead,
    cacheWriteTokens: count(usage.input_tokens_details?.cache_write_tokens),
  }
  return Object.fromEntries(Object.entries(result).filter(([, value]) => value !== undefined))
}

function chatError(error: unknown): ConsoleChatError {
  const object = record(error)
  return {
    message: typeof object?.message === 'string' ? object.message : String(error),
    ...(typeof object?.status === 'number' ? { status: object.status } : {}),
    ...(typeof object?.code === 'string' ? { code: object.code } : {}),
    ...(record(object?.params) ? { params: object?.params as Record<string, unknown> } : {}),
    ...(object?.source === 'stream' ? { source: 'stream' as const } : {}),
  }
}

// Keep the browser request default in sync with protocol::ir::default_max_output_tokens.
function defaultMaxOutputTokens({ max_output_tokens: output, context_window: context }: ConsoleModel): number {
  const fallback = 64_000
  const validContext = context != null && Number.isSafeInteger(context) && context > 0 ? context : null
  if (output != null && Number.isSafeInteger(output) && output > 0) {
    return validContext != null ? Math.min(output, validContext) : output
  }
  return validContext != null ? Math.min(fallback, validContext) : fallback
}

interface ActiveRequest {
  abort: AbortController
  message: ConsoleAssistantMessage
  generation: ConsoleGeneration
  reasoningItems: Map<number, ReasoningItem>
  outputBlocks: Map<number, ConsoleOutputBlock>
}

interface ReasoningItem {
  id: string
  at: number
  live: boolean
  followed: boolean
  summary: Map<number, string>
  content: Map<number, string>
  platformActivity?: ConsolePlatformActivityBlock
}

function orderedParts(parts: Map<number, string>): string {
  return [...parts]
    .sort(([a], [b]) => a - b)
    .map(([, text]) => text)
    .join('')
}

/**
 * 正文增量或非 reasoning 输出项（消息、工具调用）开始时，标记排在它之前的思考。
 * 缺少 `output_index` 时无法定位，按其后于全部已知思考处理。
 */
function followReasoning(active: ActiveRequest, outputIndex: number | undefined): boolean {
  let changed = false
  for (const [index, item] of active.reasoningItems) {
    if (item.followed || (outputIndex !== undefined && index >= outputIndex)) continue
    item.followed = true
    changed = true
  }
  if (changed) syncFollowedThinking(active)
  return changed
}

// 公开 id 可能晚于首个增量到达，因此每次思考更新后都按当前 id 重建。
function syncFollowedThinking(active: ActiveRequest): void {
  active.generation.followedThinkingIds = [...active.reasoningItems.values()]
    .filter((item) => item.followed)
    .map((item) => item.id)
}

/** Only public Responses item/part events supply readable reasoning. */
function updateReasoning(active: ActiveRequest, event: ConsoleResponsesEvent, at: number): boolean {
  const outputItem = record(event.item)
  const part = record(event.part)
  const itemEvent = event.type === 'response.output_item.added' || event.type === 'response.output_item.done'
  const summaryEvent = event.type.startsWith('response.reasoning_summary_')
  const contentEvent =
    event.type.startsWith('response.reasoning_text.') ||
    (event.type.startsWith('response.content_part.') && part?.type === 'reasoning_text')
  if ((!itemEvent || outputItem?.type !== 'reasoning') && !summaryEvent && !contentEvent) return false
  const publicId = typeof outputItem?.id === 'string' ? outputItem.id : event.item_id
  const existingIndex = publicId ? [...active.reasoningItems].find(([, item]) => item.id === publicId)?.[0] : undefined
  const index = event.output_index ?? existingIndex ?? 0
  let item = active.reasoningItems.get(index)
  if (!item) {
    item = {
      id: publicId ?? `${active.message.id}:reasoning:${index}`,
      at,
      live: true,
      followed: false,
      summary: new Map(),
      content: new Map(),
    }
    active.reasoningItems.set(index, item)
  } else if (publicId) item.id = publicId
  if (itemEvent) {
    item.live = event.type !== 'response.output_item.done' && outputItem?.status !== 'completed'
    const platformActivity = parsePlatformActivityBlock(outputItem?.stravia_activity, item.id, item.at, item.live)
    if (platformActivity) {
      item.platformActivity = platformActivity
    } else {
      if (Array.isArray(outputItem?.summary)) {
        item.summary = new Map(outputItem.summary.map((value, partIndex) => [partIndex, readableParts([value])]))
      }
      if (Array.isArray(outputItem?.content)) {
        item.content = new Map(outputItem.content.map((value, partIndex) => [partIndex, readableParts([value])]))
      } else if (typeof outputItem?.text === 'string') item.content = new Map([[0, outputItem.text]])
    }
  } else {
    // 结构化活动用本地文案渲染；摘要增量只供不识别活动元数据的客户端阅读。
    if (item.platformActivity) return false
    const parts = summaryEvent ? item.summary : item.content
    const partIndex = (summaryEvent ? event.summary_index : event.content_index) ?? 0
    if (event.type.endsWith('.delta')) {
      parts.set(partIndex, (parts.get(partIndex) ?? '') + (event.delta ?? ''))
    } else if (typeof event.text === 'string') {
      parts.set(partIndex, event.text)
    } else if (typeof part?.text === 'string') {
      parts.set(partIndex, part.text)
    }
  }
  const ordered = [...active.reasoningItems]
    .filter(([, value]) => !value.platformActivity)
    .sort(([a], [b]) => a - b)
    .map(([, value]) => value)
  active.generation.summary = ordered.map((value) => orderedParts(value.summary)).join('')
  active.generation.reasoning = ordered.map((value) => orderedParts(value.content)).join('')
  active.generation.activities = ordered
    .map((value): ThinkingActivity => ({
      kind: 'thinking',
      id: value.id,
      at: value.at,
      live: value.live,
      text: consoleVisibleText(orderedParts(value.summary)) || consoleVisibleText(orderedParts(value.content)),
    }))
    .filter(hasVisibleThinkingText)
  syncFollowedThinking(active)
  return true
}

export class ConsoleChatController {
  private conversations: ConsoleConversation[] = []
  private preferences: ConsoleChatPreferences = {}
  private apiKeys: ConsoleApiKey[] = []
  private models: ConsoleModel[] = []
  private currentId: string | null = null
  private draftKey: string | null = null
  private draftModel: string | null = null
  private draftThinking: ConsoleThinkingSelection = 'default'
  private active = new Map<string, ActiveRequest>()
  private loading = true
  private loadError: unknown = null
  private catalogError: unknown = null
  private storageError: unknown = null
  private inputError: ConsoleChatError | null = null
  private writes: Promise<void> = Promise.resolve()
  private starting?: Promise<void>
  private catalogEpoch = 0
  private catalogLoaded = false
  // 持久化删除期间禁止新请求；失败时保留可重试的停止历史。
  private deleting = new Set<string>()
  private titleInFlight = new Set<string>()
  private clearing = false

  constructor(private readonly options: ConsoleChatControllerOptions) {}

  private now(): number {
    return (this.options.now ?? Date.now)()
  }
  private time(): string {
    return new Date(this.now()).toISOString()
  }
  private id(): string {
    return (this.options.createId ?? createUuid)()
  }
  private current(): ConsoleConversation | null {
    return this.conversations.find((conversation) => conversation.id === this.currentId) ?? null
  }
  private keys(): ConsoleApiKey[] {
    return this.apiKeys.filter((key) => !apiKeyReadOnlyReason(key, this.now()))
  }
  private allowedModels(keyId: string | null): ConsoleModel[] {
    const key = this.apiKeys.find((candidate) => candidate.id === keyId)
    return key ? this.models.filter((model) => model.is_enabled) : []
  }
  readOnlyReasonFor(id: string): ConsoleReadOnlyReason | null {
    if (!this.catalogLoaded) return null
    const conversation = this.conversations.find((candidate) => candidate.id === id)
    return conversation
      ? apiKeyReadOnlyReason(
          this.apiKeys.find((key) => key.id === conversation.apiKeyId),
          this.now(),
        )
      : null
  }
  private blocker(): ConsoleChatBlocker | null {
    if (!this.models.length) return 'no-models'
    if (!this.models.some((model) => model.is_enabled)) return 'disabled-models'
    if (!this.apiKeys.length) return 'no-keys'
    if (!this.keys().length) return 'unavailable-keys'
    return null
  }
  get snapshot(): ConsoleChatSnapshot {
    // 响应式壳依赖值身份变化；仅复制可变的对话与消息壳，不复制原样回放的输出项。
    const conversations = this.conversations.map((conversation) => ({
      ...conversation,
      messages: conversation.messages.map((message) => ({ ...message })),
    }))
    const current = conversations.find((conversation) => conversation.id === this.currentId) ?? null
    const selectedKeyId = current?.apiKeyId ?? this.draftKey
    const candidates = this.allowedModels(selectedKeyId)
    const selectedModelId = current ? current.selectedModelId : this.draftModel
    const model = candidates.find((candidate) => candidate.id === selectedModelId)
    const lastMessage = current?.messages.at(-1)
    return {
      conversations,
      currentConversation: current,
      currentConversationId: this.currentId,
      missingConversation: this.currentId !== null && current === null,
      loading: this.loading,
      loadError: this.loadError,
      catalogError: this.catalogError,
      storageError: this.storageError,
      inputError: this.inputError,
      historyHasImages: !!current?.messages.some((message) => message.role === 'user' && message.images?.length),
      modelSupportsImages: model?.supports_image_input === true,
      keyCandidates: this.keys(),
      modelCandidates: candidates,
      selectedKeyId,
      selectedModelId: model?.id ?? null,
      thinkingSelection: current?.thinkingSelection ?? this.draftThinking,
      thinkingLevels: [...new Set(model?.supported_thinking_levels ?? [])],
      readOnlyReason: current ? this.readOnlyReasonFor(current.id) : null,
      retryModelAvailable:
        lastMessage?.role === 'assistant' && candidates.some((candidate) => candidate.model_id === lastMessage.routeId),
      blocker: this.loading || this.loadError || this.catalogError ? null : this.blocker(),
      generations: Object.fromEntries(
        [...this.active].map(([id, request]) => [
          id,
          {
            ...request.generation,
            activities: request.generation.activities.map((activity) => ({ ...activity })),
            followedThinkingIds: [...request.generation.followedThinkingIds],
          },
        ]),
      ),
    }
  }
  private publish(): void {
    this.options.onSnapshot?.(this.snapshot)
  }
  private write(operation: () => Promise<void>): Promise<boolean> {
    const pending = this.writes
      .then(operation)
      .then(
        () => {
          this.storageError = null
          return true
        },
        (error: unknown) => {
          this.storageError = error
          return false
        },
      )
      .then((saved) => {
        this.publish()
        return saved
      })
    this.writes = pending.then(() => {})
    return pending
  }
  private save(conversation: ConsoleConversation): Promise<boolean> {
    // 入队时捕获快照，避免前一个 IndexedDB 事务结束后写入更新的内容。
    const checkpoint = structuredClone(conversation)
    return this.write(() => {
      const current = this.conversations.find((item) => item.id === checkpoint.id)
      if (!current) return Promise.resolve()
      // 标题及来源只取已提交值，流式检查点不能覆盖并发重命名或复活已删除记录。
      checkpoint.title = current.title
      checkpoint.titleSource = current.titleSource
      return this.options.store.saveConversation(checkpoint)
    })
  }
  private remember(): void {
    const { projectId } = this.options
    const state = this.snapshot
    this.preferences = {
      ...(state.selectedKeyId ? { apiKeyId: state.selectedKeyId } : {}),
      ...(state.selectedModelId ? { modelId: state.selectedModelId } : {}),
    }
    const preferences = { ...this.preferences }
    void this.write(() => this.options.store.savePreferences(preferences, projectId))
  }
  private reconcile(): void {
    const keys = this.keys()
    if (!keys.some((key) => key.id === this.draftKey)) this.draftKey = keys.length === 1 ? keys[0].id : null
    const models = this.allowedModels(this.draftKey)
    if (!models.some((model) => model.id === this.draftModel))
      this.draftModel = models.length === 1 ? models[0].id : null
    if (
      this.draftThinking !== 'default' &&
      !models.find((model) => model.id === this.draftModel)?.supported_thinking_levels.includes(this.draftThinking)
    ) {
      this.draftThinking = 'default'
    }
    for (const conversation of this.conversations) {
      const available = this.allowedModels(conversation.apiKeyId)
      if (!available.length) continue
      const model = available.find((candidate) => candidate.id === conversation.selectedModelId)
      if (!model) conversation.selectedModelId = available.length === 1 ? available[0].id : ''
      const selected = available.find((candidate) => candidate.id === conversation.selectedModelId)
      if (
        conversation.thinkingSelection !== 'default' &&
        !selected?.supported_thinking_levels.includes(conversation.thinkingSelection)
      ) {
        conversation.thinkingSelection = 'default'
      }
    }
  }
  start(): Promise<void> {
    this.starting ??= this.initialize().finally(() => {
      if (this.loadError) this.starting = undefined
    })
    return this.starting
  }
  private async initialize(): Promise<void> {
    this.loading = true
    this.loadError = null
    this.publish()
    await Promise.all([
      this.options.store.load(this.options.projectId).then(
        (loaded) => {
          for (const item of loaded.conversations) item.updatedAt = lastUserInputAt(item)
          this.conversations = loaded.conversations.sort(newestInputFirst)
          this.preferences = loaded.preferences
          this.draftKey = loaded.preferences.apiKeyId ?? null
          this.draftModel = loaded.preferences.modelId ?? null
          this.storageError = null
        },
        (error: unknown) => {
          this.loadError = error
          this.storageError = error
        },
      ),
      this.refreshCatalog(),
    ])
    this.reconcile()
    this.loading = false
    this.publish()
  }
  async refreshCatalog(): Promise<void> {
    const epoch = ++this.catalogEpoch
    try {
      const catalog = await this.options.catalog.read()
      if (epoch !== this.catalogEpoch) return
      this.apiKeys = catalog.apiKeys.filter((key) => key.project_id === this.options.projectId)
      this.models = catalog.models.filter((model) => model.purpose === 'inference')
      this.catalogLoaded = true
      this.catalogError = null
      this.reconcile()
    } catch (error) {
      if (epoch === this.catalogEpoch) this.catalogError = error
    }
    this.publish()
  }
  refreshEligibility(): void {
    this.reconcile()
    this.publish()
  }
  newConversation(): void {
    this.inputError = null
    this.currentId = null
    this.draftKey = this.preferences.apiKeyId ?? null
    this.draftModel = this.preferences.modelId ?? null
    this.draftThinking = 'default'
    this.reconcile()
    this.publish()
  }
  openConversation(id: string | null): void {
    this.inputError = null
    if (id === null) {
      this.newConversation()
      return
    }
    this.currentId = id
    this.publish()
  }
  selectKey(id: string | null): void {
    if (this.currentId !== null) return
    this.draftKey = this.keys().some((key) => key.id === id) ? id : null
    this.draftModel = null
    this.reconcile()
    this.remember()
    this.publish()
  }
  selectModel(id: string | null): void {
    const current = this.current()
    if (this.currentId !== null && !current) return
    if (this.clearing || (current && (this.deleting.has(current.id) || this.readOnlyReasonFor(current.id)))) return
    this.inputError = null
    const available = this.allowedModels(current?.apiKeyId ?? this.draftKey)
    const selected = available.find((model) => model.id === id)
    if (current) {
      current.selectedModelId = selected?.id ?? ''
      if (
        current.thinkingSelection !== 'default' &&
        !selected?.supported_thinking_levels.includes(current.thinkingSelection)
      ) {
        current.thinkingSelection = 'default'
      }
      void this.save(current)
    } else {
      this.draftModel = selected?.id ?? null
      if (this.draftThinking !== 'default' && !selected?.supported_thinking_levels.includes(this.draftThinking)) {
        this.draftThinking = 'default'
      }
    }
    this.remember()
    this.publish()
  }
  selectThinking(selection: ConsoleThinkingSelection): void {
    if (selection !== 'default' && !this.snapshot.thinkingLevels.includes(selection)) return
    const current = this.current()
    if (this.clearing || (current && (this.deleting.has(current.id) || this.readOnlyReasonFor(current.id)))) return
    if (current) {
      current.thinkingSelection = selection
      void this.save(current)
    } else if (this.currentId === null) this.draftThinking = selection
    this.publish()
  }
  private reasoning(model: ConsoleModel, selection: ConsoleThinkingSelection): ConsoleResponsesRequest['reasoning'] {
    const effort = selection === 'default' ? model.default_thinking_level : selection
    return { summary: 'auto', ...(effort ? { effort: effort === 'off' ? 'none' : effort } : {}) }
  }
  private canSend(conversation?: ConsoleConversation): boolean {
    return (
      !this.loading &&
      !this.loadError &&
      !this.catalogError &&
      !this.blocker() &&
      !this.clearing &&
      (!conversation ||
        (!this.deleting.has(conversation.id) &&
          !this.active.has(conversation.id) &&
          !this.readOnlyReasonFor(conversation.id)))
    )
  }
  private imagesCompatible(
    model: ConsoleModel,
    messages: ConsoleMessage[],
    images: ConsoleImageAttachment[] = [],
  ): boolean {
    this.inputError = null
    if (
      model.supports_image_input === true ||
      (!images.length && !messages.some((message) => message.role === 'user' && message.images?.length))
    )
      return true
    this.inputError = {
      code: 'CONSOLE_IMAGE_INPUT_UNSUPPORTED',
      message: 'This model does not support images in this message or conversation. Choose an image-capable model.',
    }
    this.publish()
    return false
  }
  async send(text: string, images: ConsoleImageAttachment[] = []): Promise<boolean> {
    this.inputError = null
    if (!text.trim() || this.snapshot.missingConversation) return false
    if (
      images.some(
        (image) =>
          !['image/png', 'image/jpeg', 'image/webp'].includes(image.mediaType) ||
          !image.dataUrl.startsWith(`data:${image.mediaType};base64,`) ||
          !/^[A-Za-z0-9+/]+={0,2}$/.test(image.dataUrl.slice(image.dataUrl.indexOf(',') + 1)),
      )
    ) {
      this.inputError = {
        code: 'CONSOLE_IMAGE_ATTACHMENT_INVALID',
        message: 'Only original PNG, JPEG and WebP images are supported.',
      }
      this.publish()
      return false
    }
    let conversation = this.current()
    if (!this.canSend(conversation ?? undefined)) {
      this.refreshEligibility()
      return false
    }
    const state = this.snapshot
    const key = this.keys().find((candidate) => candidate.id === state.selectedKeyId)
    const model = state.modelCandidates.find((candidate) => candidate.id === state.selectedModelId)
    if (!key || !model || !this.imagesCompatible(model, conversation?.messages ?? [], images)) return false
    const isNew = !conversation
    if (!conversation) {
      const firstLine = text.trim().split(/\r?\n/, 1)[0]
      const title = [...new Intl.Segmenter(undefined, { granularity: 'grapheme' }).segment(firstLine)]
        .slice(0, 40)
        .map((segment) => segment.segment)
        .join('')
      conversation = {
        id: this.id(),
        title,
        titleSource: 'fallback',
        projectId: this.options.projectId,
        apiKeyId: key.id,
        apiKeyName: key.name,
        selectedModelId: model.id,
        thinkingSelection: state.thinkingSelection,
        createdAt: this.time(),
        updatedAt: this.time(),
        messages: [],
      }
      this.conversations.push(conversation)
      this.currentId = conversation.id
    }
    const previousMessages = [...conversation.messages]
    conversation.messages.push({
      id: this.id(),
      role: 'user',
      text,
      ...(images.length ? { images: images.map((image) => ({ ...image })) } : {}),
      createdAt: this.time(),
    })
    this.remember()
    const result = await this.generate(conversation, model, state.thinkingSelection, previousMessages)
    if (
      !result &&
      conversation.messages.length === previousMessages.length &&
      isNew &&
      this.conversations.includes(conversation)
    ) {
      this.conversations = this.conversations.filter((item) => item !== conversation)
      if (this.currentId === conversation.id) this.currentId = null
      this.publish()
    } else if (result) {
      this.triggerAutoTitle(conversation)
    }
    return result
  }
  private triggerAutoTitle(conversation: ConsoleConversation): void {
    if (conversation.titleSource !== 'fallback' || !this.options.generateTitle) return
    if (this.titleInFlight.has(conversation.id)) return
    const lastMessage = conversation.messages.at(-1)
    if (lastMessage?.role !== 'assistant') return
    const userMessage = [...conversation.messages].reverse().find((message) => message.role === 'user')
    if (!userMessage || !userMessage.text.trim()) return
    const assistantText = consoleAssistantContent(lastMessage).text.trim()
    void this.maybeGenerateTitle(conversation.id, conversation.apiKeyId, userMessage.text, assistantText || undefined)
  }
  private async maybeGenerateTitle(
    conversationId: string,
    apiKeyId: string,
    userMessage: string,
    assistantMessage?: string,
  ): Promise<void> {
    const generateTitle = this.options.generateTitle
    if (!generateTitle || this.titleInFlight.has(conversationId)) return
    this.titleInFlight.add(conversationId)
    let generated: string | null
    try {
      generated = await generateTitle({ apiKeyId, userMessage, assistantMessage })
    } catch {
      return
    } finally {
      this.titleInFlight.delete(conversationId)
    }
    const nextTitle = generated?.trim()
    if (!nextTitle || this.clearing || this.deleting.has(conversationId)) return
    const conversation = this.conversations.find((candidate) => candidate.id === conversationId)
    if (!conversation || conversation.titleSource === 'manual') return
    await this.write(async () => {
      const latest = this.conversations.find((candidate) => candidate.id === conversationId)
      if (!latest || latest.titleSource === 'manual' || this.clearing || this.deleting.has(conversationId)) return
      const checkpoint = structuredClone(latest)
      checkpoint.title = nextTitle
      checkpoint.titleSource = 'generated'
      await this.options.store.saveConversation(checkpoint)
      latest.title = nextTitle
      latest.titleSource = 'generated'
    })
  }
  async retry(): Promise<void> {
    const conversation = this.current()
    if (!conversation || !this.canSend(conversation)) {
      this.refreshEligibility()
      return
    }
    const last = conversation.messages.at(-1)
    if (last?.role !== 'assistant' || last.status !== 'failed') return
    const model = this.allowedModels(conversation.apiKeyId).find((candidate) => candidate.model_id === last.routeId)
    if (!model || !this.imagesCompatible(model, conversation.messages)) return
    const replacement = conversation.messages.slice(0, -1)
    const result = await this.generate(
      conversation,
      model,
      last.thinkingLevel,
      conversation.messages,
      replacement,
      last.requestReasoning,
    )
    if (result) this.triggerAutoTitle(conversation)
  }
  async regenerate(): Promise<void> {
    const conversation = this.current()
    if (!conversation || !this.canSend(conversation)) {
      this.refreshEligibility()
      return
    }
    const last = conversation.messages.at(-1)
    const model = this.snapshot.modelCandidates.find((candidate) => candidate.id === conversation.selectedModelId)
    if (last?.role !== 'assistant' || !model || !this.imagesCompatible(model, conversation.messages)) return
    const replacement = conversation.messages.slice(0, -1)
    const result = await this.generate(
      conversation,
      model,
      conversation.thinkingSelection,
      conversation.messages,
      replacement,
    )
    if (result) this.triggerAutoTitle(conversation)
  }
  /**
   * 以新文本替换一条历史用户消息并按当前模型与强度重新生成；原图片保留，该消息之后的轮次被丢弃。
   * 本地保存失败时由 `generate` 恢复编辑前的完整历史。
   */
  async edit(messageId: string, text: string): Promise<boolean> {
    this.inputError = null
    const conversation = this.current()
    if (!text.trim() || !conversation) return false
    if (!this.canSend(conversation)) {
      this.refreshEligibility()
      return false
    }
    const index = conversation.messages.findIndex((message) => message.id === messageId)
    const original = conversation.messages[index]
    if (original?.role !== 'user') return false
    const model = this.snapshot.modelCandidates.find((candidate) => candidate.id === conversation.selectedModelId)
    const kept = conversation.messages.slice(0, index)
    if (!model || !this.imagesCompatible(model, kept, original.images)) return false
    const replacement = kept
    replacement.push({ ...original, id: this.id(), text, createdAt: this.time() })
    const result = await this.generate(
      conversation,
      model,
      conversation.thinkingSelection,
      conversation.messages,
      replacement,
    )
    if (result) this.triggerAutoTitle(conversation)
    return result
  }
  private async generate(
    conversation: ConsoleConversation,
    model: ConsoleModel,
    selection: ConsoleThinkingSelection,
    previousMessages: ConsoleMessage[],
    replacement?: ConsoleMessage[],
    reasoning = this.reasoning(model, selection),
  ): Promise<boolean> {
    const request: ConsoleResponsesRequest = {
      model: model.model_id,
      max_output_tokens: defaultMaxOutputTokens(model),
      input: replay(replacement ?? conversation.messages),
      stream: true,
      reasoning,
    }
    const previousUpdatedAt = conversation.updatedAt
    const message: ConsoleAssistantMessage = {
      id: this.id(),
      role: 'assistant',
      status: 'stopped',
      routeId: request.model,
      thinkingLevel: selection,
      requestReasoning: { ...request.reasoning },
      outputItems: [],
      partialText: '',
      elapsedMs: 0,
      createdAt: this.time(),
    }
    const active: ActiveRequest = {
      abort: new AbortController(),
      message,
      generation: { text: '', summary: '', reasoning: '', activities: [], followedThinkingIds: [], blocks: [] },
      reasoningItems: new Map(),
      outputBlocks: new Map(),
    }
    const alive = () => this.active.get(conversation.id) === active && this.conversations.includes(conversation)
    // Edits, retries and regenerations replace saved history. Keep the original visible and
    // checkpointable until the project-scoped key lookup succeeds, even on stop/pagehide.
    let verifiedKey: string | undefined
    this.active.set(conversation.id, active)
    if (replacement) {
      this.publish()
      try {
        verifiedKey = await this.options.catalog.revealKey(conversation.apiKeyId)
      } catch (error) {
        if (!alive()) return false
        this.active.delete(conversation.id)
        this.inputError = chatError(error)
        await this.refreshCatalog()
        return false
      }
      if (!alive()) return false
      conversation.messages = replacement
    }
    // 发送和编辑重发都会在这里提交输入；流式检查点无需重排整份历史。
    conversation.updatedAt = lastUserInputAt(conversation)
    this.conversations.sort(newestInputFirst)
    conversation.messages.push(message)
    this.publish()
    if (!(await this.save(conversation))) {
      if (this.active.get(conversation.id) === active) {
        this.active.delete(conversation.id)
        conversation.messages = previousMessages
        conversation.updatedAt = previousUpdatedAt
        this.conversations.sort(newestInputFirst)
        this.publish()
      }
      return false
    }
    const elapsed = () => Math.max(0, this.now() - Date.parse(message.createdAt))
    try {
      if (!alive()) return false
      const apiKey = verifiedKey ?? (await this.options.catalog.revealKey(conversation.apiKeyId))
      if (!alive()) return false
      let terminal = false
      for await (const event of this.options.transport.stream({ apiKey, request, signal: active.abort.signal })) {
        if (!alive()) return false
        message.elapsedMs = elapsed()
        const generation = active.generation
        if (event.type === 'response.output_text.delta' || event.type === 'response.refusal.delta') {
          generation.text += event.delta ?? ''
          const index = event.output_index ?? Math.max(-1, ...active.reasoningItems.keys()) + 1
          const id = `${message.id}:text:${index}`
          // 已发布快照与 keyed 子块持有旧对象；后续分片必须发布新身份。
          const previousBlock = active.outputBlocks.get(index)
          active.outputBlocks.set(index, {
            kind: 'text',
            id,
            text: (previousBlock?.kind === 'text' ? previousBlock.text : '') + (event.delta ?? ''),
          })
          followReasoning(active, event.output_index)
        } else if (updateReasoning(active, event, this.now())) {
          for (const [index, item] of active.reasoningItems) {
            if (item.platformActivity) {
              active.outputBlocks.set(index, item.platformActivity)
              continue
            }
            const activity = generation.activities.find((activity) => activity.id === item.id)
            if (activity) active.outputBlocks.set(index, activity)
            else active.outputBlocks.delete(index)
          }
        } else if (event.type === 'response.output_item.added') {
          // 消息或工具调用等非 reasoning 输出项开始；只有其收起思考时才需要发布。
          if (!followReasoning(active, event.output_index)) continue
        } else if (event.type === 'error' || event.type === 'response.failed') {
          // 失败终态可能带有已消耗的真实用量；没有报告时保持未知。
          const usage = tokenUsage(event.response?.usage)
          if (usage) message.usage = usage
          const failure = event.response?.error ??
            event.error ?? { message: event.message ?? 'Response failed', code: event.code }
          throw Object.assign(new Error(failure.message), failure, { source: 'stream' as const })
        } else if (event.type === 'response.completed' || event.type === 'response.incomplete') {
          const response = event.response
          if (!response) throw new Error('Response ended without a result')
          const usage = tokenUsage(response.usage)
          if (usage) message.usage = usage
          if (response.error || response.status === 'failed') {
            throw Object.assign(new Error(response.error?.message ?? 'Response failed'), response.error, {
              source: 'stream' as const,
            })
          }
          message.status =
            response.status === 'incomplete' || event.type === 'response.incomplete' ? 'incomplete' : 'completed'
          message.outputItems = response.output ?? []
          delete message.partialText
          delete message.partialThinking
          delete message.partialActivities
          delete message.partialBlocks
          generation.activities = consoleReasoningActivities(message)
          generation.blocks = consoleAssistantBlocks(message)
          this.publish()
          terminal = true
          break
        } else continue
        generation.blocks = [...active.outputBlocks].sort(([a], [b]) => a - b).map(([, block]) => block)
        // 流式检查点按 stopped 持久化，刷新时不依赖卸载阶段的异步写入。
        message.partialText = consoleVisibleText(generation.text)
        message.partialActivities = generation.activities.map((activity) => ({ ...activity, live: false }))
        message.partialBlocks = generation.blocks.map((block) =>
          block.kind === 'thinking' || block.kind === 'platform-activity' ? { ...block, live: false } : { ...block },
        )
        message.partialThinking = message.partialActivities.map((activity) => activity.text).join('\n\n')
        this.publish()
        if (!(await this.save(conversation))) {
          active.abort.abort()
          throw this.storageError
        }
      }
      if (!alive()) return false
      if (!terminal) throw new Error('Response stream ended before completion')
    } catch (error) {
      if (!alive()) return false
      message.elapsedMs = elapsed()
      if (active.abort.signal.aborted && !this.storageError) message.status = 'stopped'
      else {
        message.status = 'failed'
        message.outputItems = []
        message.error = chatError(error)
        if (
          message.error.status === 401 ||
          message.error.status === 403 ||
          message.error.status === 404 ||
          [
            'invalid_api_key',
            'authentication_error',
            'unauthorized',
            'STRAVIA_AUTH_ERROR',
            'STRAVIA_FORBIDDEN',
            'STRAVIA_NOT_FOUND',
            'model_not_found',
          ].includes(message.error.code ?? '')
        ) {
          await this.refreshCatalog()
        }
      }
    }
    if (!alive()) return false
    this.active.delete(conversation.id)
    this.publish()
    const saved = await this.save(conversation)
    return saved && (message.status === 'completed' || message.status === 'incomplete')
  }
  async stop(id = this.currentId ?? ''): Promise<void> {
    const active = this.active.get(id)
    const conversation = this.conversations.find((candidate) => candidate.id === id)
    if (!active || !conversation) return
    this.active.delete(id)
    active.abort.abort()
    active.message.status = 'stopped'
    active.message.elapsedMs = Math.max(0, this.now() - Date.parse(active.message.createdAt))
    active.message.partialText = consoleVisibleText(active.generation.text)
    active.message.partialThinking =
      consoleVisibleText(active.generation.summary) || consoleVisibleText(active.generation.reasoning)
    active.message.partialActivities = active.generation.activities.map((activity) => ({ ...activity, live: false }))
    active.message.partialBlocks = active.generation.blocks?.map((block) =>
      block.kind === 'thinking' ? { ...block, live: false } : { ...block },
    )
    this.publish()
    await this.save(conversation)
  }
  async stopAll(): Promise<void> {
    await Promise.all([...this.active.keys()].map((id) => this.stop(id)))
  }
  async rename(id: string, title: string): Promise<void> {
    const conversation = this.conversations.find((candidate) => candidate.id === id)
    if (!conversation || !title.trim() || this.clearing || this.deleting.has(id)) return
    const nextTitle = title.trim()
    if (
      !(await this.write(async () => {
        const checkpoint = structuredClone(conversation)
        checkpoint.title = nextTitle
        checkpoint.titleSource = 'manual'
        await this.options.store.saveConversation(checkpoint)
        conversation.title = nextTitle
        conversation.titleSource = 'manual'
      }))
    )
      throw this.storageError
    this.publish()
  }
  async delete(id: string): Promise<void> {
    if (!this.conversations.some((item) => item.id === id)) return
    this.deleting.add(id)
    try {
      await this.stop(id)
      if (!(await this.write(() => this.options.store.deleteConversation(id)))) throw this.storageError
      this.conversations = this.conversations.filter((conversation) => conversation.id !== id)
      if (this.currentId === id) this.newConversation()
    } finally {
      this.deleting.delete(id)
      this.publish()
    }
  }
  async clearAll(): Promise<void> {
    this.clearing = true
    try {
      await this.stopAll()
      if (!(await this.write(() => this.options.store.clearConversations(this.conversations.map((item) => item.id)))))
        throw this.storageError
      this.conversations = []
      this.newConversation()
    } finally {
      this.clearing = false
      this.publish()
    }
  }
  findConversations(query: string): ConsoleConversation[] {
    const normalized = query.trim().toLocaleLowerCase()
    return this.snapshot.conversations.filter(
      (conversation) =>
        !normalized ||
        conversation.title.toLocaleLowerCase().includes(normalized) ||
        conversation.messages.some((message) => {
          const assistant = message.role === 'assistant' ? consoleAssistantContent(message) : null
          const content =
            message.role === 'user' ? message.text : `${assistant?.text ?? ''}\n${assistant?.thinking ?? ''}`
          return content.toLocaleLowerCase().includes(normalized)
        }),
    )
  }
}
