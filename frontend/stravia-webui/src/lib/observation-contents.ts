import { boundedHead, boundedTail } from './bounded-text'
import type { ObservationContent, ObservationContentRef, ObservationContentsResponse } from './types/observation'

/**
 * 按 RFC 9110 §8.8.3 校验并提取实体标签（含引号的 `opaque-tag`），用于弱比较。
 * 规则：仅允许外层 OWS（首尾空白）、可选区分大小写的 `W/` 前缀（与引号间不得有空白），
 * 且实体标签必须以 `"` 包裹，内部仅允许 RFC 9110 `etagc`（`%x21 / %x23-7E / obs-text`）。
 */
const OPAQUE_TAG_RE = /^"[\x21\x23-\x7e\x80-\xff]*"$/

function normalizeWeakEtag(etag: string): string | null {
  const trimmed = etag.trim()
  const opaqueTag = trimmed.startsWith('W/') ? trimmed.slice(2) : trimmed
  return OPAQUE_TAG_RE.test(opaqueTag) ? opaqueTag : null
}

/**
 * 判断两个 ETag 在 RFC 9110 弱比较语义下是否等价（不依赖具体前缀版本）。
 * 反向代理（如 Caddy/Nginx）在压缩响应时会把后端强 ETag（如 `"tag"`）改写为弱 ETag（`W/"tag"`），
 * 但 304 响应仍可能携带强或弱形式；弱比较要求两者的实体标签（含引号）完全一致且语法合法。
 */
export function weakEtagsMatch(left: string | null | undefined, right: string | null | undefined): boolean {
  if (!left || !right) return false
  const a = normalizeWeakEtag(left)
  const b = normalizeWeakEtag(right)
  return a !== null && a === b
}

/** 服务端单次请求最多接受的 id 数。 */
export const CONTENTS_REQUEST_LIMIT = 256
const MAX_INTERACTION_IDS = 64
// 按编码后的字节数限制两组 ID，另为路径、参数名和项目作用域预留空间。
const ID_QUERY_BUDGET = 4000
/** 内存缓存按原始字节数计的上限；超过后淘汰最久未使用的请求快照。 */
const CACHE_BUDGET_BYTES = 8 * 1024 * 1024
/** 每份快照的固定开销（键、ETag、Map），避免只含「不存在」的快照不计入预算。 */
const SNAPSHOT_OVERHEAD_BYTES = 256
/** 预览逐窗口读取引用；窗口内的 id 合并为一次请求。 */
const PREVIEW_WINDOW = 8
/** 卡片预览内存缓存上限：重挂载时先同步展示上次结果，再异步按 ETag 校验。 */
const PREVIEW_CACHE_MAX_ENTRIES = 256
const PREVIEW_CACHE_MAX_CHARS = 512 * 1024

/** 带验证器发起一次内容请求；`etag` 为 `null` 表示没有可验证的快照。 */
export type ContentsFetcher = (
  interactionIds: string[],
  ids: number[],
  etag: string | null,
  onReplay: () => void,
) => Promise<ObservationContentsResponse>

/** 引用的 content_id 序列；引用序列相同即卡片展示的正文相同。 */
export function contentRefsKey(summary: { refs: readonly ObservationContentRef[] }): string {
  return summary.refs.map((ref) => ref.content_id).join(',')
}

/** 文本单元直接取字符串，JSON 单元取紧凑序列化，与服务端拼接语义一致。 */
export function contentText(content: ObservationContent): string {
  return content.format === 'text' && typeof content.body === 'string' ? content.body : JSON.stringify(content.body)
}

interface Pending {
  interactionId: string
  id: number
  authEpoch: number
  promise: Promise<ObservationContent | null>
  resolve: (content: ObservationContent | null) => void
  reject: (error: unknown) => void
}

/** 某个请求键（升序 id 块）最近一次成功响应：服务端 ETag 与当时返回的正文。 */
interface Snapshot {
  etag: string
  bodies: Map<number, ObservationContent>
  bytes: number
}

/**
 * 批量读取 Observation 正文。
 * 正文按当前凭据映射遮蔽，同一 id 在映射变化后内容会不同，所以缓存不以 id 为键：
 * 每次请求按「交互集合 + 升序 id 块」缓存 ETag 与正文，并总是带 `If-None-Match` 重新验证，
 * 304 复用快照正文，200 以新响应整体替换；服务端不返回的 id 不做记忆，下次读取重新询问。
 * 同一交互内相同 id 的重复读取共享在途请求；并发读取在同一微任务内合并，
 * 每次请求不超过服务端上限。
 */
export class ObservationContents {
  readonly #fetch: ContentsFetcher
  readonly #budget: number
  /** 两组 id 分别排序；Map 的插入顺序即最近使用顺序。 */
  readonly #snapshots = new Map<string, Snapshot>()
  readonly #previews = new Map<string, string>()
  readonly #inflight = new Map<string, Pending>()
  readonly #pending = new Map<string, Pending>()
  #size = 0
  #previewChars = 0
  #scheduled = false
  #scope = new AbortController()
  #authEpoch = 0

  /** 清空缓存时，仍挂载的卡片需要在新作用域重新发起未完成的读取。 */
  get scope(): AbortSignal {
    return this.#scope.signal
  }

  clear(): void {
    const previous = this.#scope
    this.#scope = new AbortController()
    // 关闭作用域时先丢弃待发项，不能将已拒绝的等待者迁移到新身份。
    for (const pending of this.#pending.values()) pending.reject(new Error('Observation scope closed'))
    this.#pending.clear()
    this.refreshAuthentication()
    previous.abort()
  }

  // 旧请求仍持有自己的等待者，但新读取不能共享旧请求。尚未发出的批次会在新身份下发送。
  refreshAuthentication(): void {
    this.#authEpoch++
    this.#inflight.clear()
    for (const [id, pending] of this.#pending) {
      pending.authEpoch = this.#authEpoch
      this.#inflight.set(id, pending)
    }
    this.#snapshots.clear()
    this.#previews.clear()
    this.#size = this.#previewChars = 0
  }

  readonly #denied?: () => void
  constructor(fetcher: ContentsFetcher, budget = CACHE_BUDGET_BYTES, denied?: () => void) {
    this.#denied = denied
    this.#fetch = fetcher
    this.#budget = budget
  }

  /** 读取一组正文；返回的 Map 对服务端不返回的 id 取 `null`。 */
  async load(interactionId: string, ids: readonly number[]): Promise<Map<number, ObservationContent | null>> {
    const requests = new Map<number, Pending>()
    for (const id of ids) if (!requests.has(id)) requests.set(id, this.#one(interactionId, id))
    const entries = await Promise.all(
      Array.from(requests, async ([id, request]) => [id, await request.promise] as const),
    )
    for (const request of requests.values())
      if (request.authEpoch !== this.#authEpoch) throw new Error('Observation scope closed')
    return new Map(entries)
  }

  /** 按引用顺序拼接全文；服务端不返回的单元跳过。 */
  async read(interactionId: string, refs: readonly ObservationContentRef[], separator: string): Promise<string> {
    const loaded = await this.load(
      interactionId,
      refs.map((ref) => ref.content_id),
    )
    return refs
      .flatMap((ref) => {
        const content = loaded.get(ref.content_id)
        return content ? [contentText(content)] : []
      })
      .join(separator)
  }

  #previewKey(
    interactionId: string,
    refs: readonly ObservationContentRef[],
    options: { separator: string; edge: 'head' | 'tail'; limit: number },
  ): string {
    return `${interactionId}\0${options.edge}:${options.limit}:${options.separator}\0${contentRefsKey({ refs })}`
  }

  /**
   * 同步读取最近一次成功拉取的预览文本（未命中返回 `null`）。
   * 供虚拟画布卡片重挂载时立即展示已有摘要，消除拖拽进出视口时的 loading 闪烁，
   * 调用方仍需异步调用 `preview()` 做 ETag 校验以感知凭据映射变更。
   */
  peekPreview(
    interactionId: string,
    refs: readonly ObservationContentRef[],
    options: { separator: string; edge: 'head' | 'tail'; limit: number },
  ): string | null {
    const key = this.#previewKey(interactionId, refs, options)
    const cached = this.#previews.get(key)
    if (cached === undefined) return null
    this.#previews.delete(key)
    this.#previews.set(key, cached)
    return cached
  }

  #rememberPreview(key: string, value: string): void {
    const previous = this.#previews.get(key)
    if (previous !== undefined) {
      this.#previews.delete(key)
      this.#previewChars -= previous.length
    }
    if (value.length > PREVIEW_CACHE_MAX_CHARS) return
    this.#previews.set(key, value)
    this.#previewChars += value.length
    while (this.#previews.size > PREVIEW_CACHE_MAX_ENTRIES || this.#previewChars > PREVIEW_CACHE_MAX_CHARS) {
      const oldest = this.#previews.entries().next().value
      if (!oldest) break
      this.#previews.delete(oldest[0])
      this.#previewChars -= oldest[1].length
    }
  }

  /**
   * 卡片预览：只读取靠近 `edge` 的引用，直到取得足够的非空文本，再裁剪到 `limit`。
   * 不读取其余引用，列表因此不随全文长度膨胀。
   */
  async preview(
    interactionId: string,
    refs: readonly ObservationContentRef[],
    options: { separator: string; edge: 'head' | 'tail'; limit: number },
  ): Promise<string> {
    const generation = this.#scope
    let authEpoch = this.#authEpoch
    const ordered = options.edge === 'head' ? refs : refs.toReversed()
    const parts: string[] = []
    let length = 0
    for (let offset = 0; offset < ordered.length && length < options.limit; offset += PREVIEW_WINDOW) {
      const window = ordered.slice(offset, offset + PREVIEW_WINDOW)
      const loaded = await this.load(
        interactionId,
        window.map((ref) => ref.content_id),
      )
      if (generation !== this.#scope || (offset > 0 && authEpoch !== this.#authEpoch))
        throw new Error('Observation scope closed')
      authEpoch = this.#authEpoch
      for (const ref of window) {
        const content = loaded.get(ref.content_id)
        if (!content) continue
        const text = contentText(content)
        parts.push(text)
        length += text.trim() ? text.length : 0
        if (length >= options.limit) break
      }
    }
    if (options.edge === 'tail') parts.reverse()
    const text = parts.join(options.separator)
    const result = options.edge === 'head' ? boundedHead(text, options.limit) : boundedTail(text, options.limit)
    this.#rememberPreview(this.#previewKey(interactionId, refs, options), result)
    return result
  }

  #one(interactionId: string, id: number): Pending {
    const key = `${interactionId}\0${id}`
    const inflight = this.#inflight.get(key)
    if (inflight) return inflight
    const request = {
      ...Promise.withResolvers<ObservationContent | null>(),
      interactionId,
      id,
      authEpoch: this.#authEpoch,
    }
    this.#pending.set(key, request)
    this.#inflight.set(key, request)
    if (!this.#scheduled) {
      this.#scheduled = true
      queueMicrotask(() => this.#flush())
    }
    return request
  }

  #flush() {
    this.#scheduled = false
    const pending = [...this.#pending].sort(
      ([, a], [, b]) => a.id - b.id || a.interactionId.localeCompare(b.interactionId),
    )
    this.#pending.clear()
    const interactions = new Set<string>()
    const ids = new Set<number>()
    let waiting = new Map<string, Pending>()
    let bytes = 0
    const send = () => {
      void this.#request([...interactions].sort(), [...ids], waiting)
      waiting = new Map()
      interactions.clear()
      ids.clear()
      bytes = 0
    }
    for (const [key, request] of pending) {
      const { interactionId, id } = request
      // SDK 会把逗号编码为 %2C。
      const interactionBytes = encodeURIComponent(interactionId).length + 3
      const idBytes = String(id).length + 3
      const newInteraction = !interactions.has(interactionId)
      const newId = !ids.has(id)
      const extra = (newInteraction ? interactionBytes : 0) + (newId ? idBytes : 0)
      if (
        waiting.size &&
        ((newInteraction && interactions.size === MAX_INTERACTION_IDS) ||
          (newId && ids.size === CONTENTS_REQUEST_LIMIT) ||
          bytes + extra > ID_QUERY_BUDGET)
      ) {
        send()
        bytes = interactionBytes + idBytes
      } else bytes += extra
      interactions.add(interactionId)
      ids.add(id)
      waiting.set(key, request)
    }
    if (waiting.size) send()
  }

  async #request(interactionIds: string[], ids: number[], waiting: Map<string, Pending>) {
    const key = `${interactionIds.join(',')}\0${ids.join(',')}`
    const generation = this.#scope
    let authEpoch = this.#authEpoch
    const current = () => generation === this.#scope && authEpoch === this.#authEpoch
    const onReplay = () => {
      if (generation !== this.#scope) return
      authEpoch = this.#authEpoch
      for (const [id, request] of waiting) {
        request.authEpoch = authEpoch
        if (!this.#inflight.has(id)) this.#inflight.set(id, request)
      }
    }
    const known = this.#snapshots.get(key)
    try {
      let response = await this.#fetch(interactionIds, ids, known?.etag ?? null, onReplay)
      if (!current()) throw new Error('Observation scope closed')
      if (response.status === 'not-modified' && known && this.#snapshots.get(key) !== known) {
        // 认证代次未变，但验证期间快照被 LRU 淘汰，必须重新取得完整正文。
        response = await this.#fetch(interactionIds, ids, null, onReplay)
        if (!current()) throw new Error('Observation scope closed')
        if (response.status === 'not-modified') throw new Error('Observation contents answered 304 without a validator')
      }
      let bodies: Map<number, ObservationContent>
      if (response.status === 'not-modified') {
        if (!known) throw new Error('Observation contents answered 304 without a validator')
        bodies = known.bodies
        this.#touch(key, known)
      } else {
        bodies = new Map(response.contents.map((content) => [content.content_id, content]))
        this.#replace(key, response.etag, bodies)
      }
      for (const [id, request] of waiting) {
        if (this.#inflight.get(id) === request) this.#inflight.delete(id)
        request.resolve(bodies.get(request.id) ?? null)
      }
    } catch (error) {
      if (current() && error && typeof error === 'object' && 'status' in error && error.status === 403) {
        this.clear()
        this.#denied?.()
      }
      for (const [id, request] of waiting) {
        if (this.#inflight.get(id) === request) this.#inflight.delete(id)
        request.reject(error)
      }
    }
  }

  #touch(key: string, snapshot: Snapshot) {
    if (this.#snapshots.get(key) !== snapshot) return
    this.#snapshots.delete(key)
    this.#snapshots.set(key, snapshot)
  }

  /** 以新响应替换该键的快照；没有 ETag 的响应无法验证，直接丢弃旧快照。 */
  #replace(key: string, etag: string | null, bodies: Map<number, ObservationContent>) {
    this.#drop(key)
    if (etag === null) return
    let bytes = SNAPSHOT_OVERHEAD_BYTES + key.length * 2
    for (const content of bodies.values()) bytes += content.raw_len
    if (bytes > this.#budget) return
    this.#snapshots.set(key, { etag, bodies, bytes })
    this.#size += bytes
    for (const [oldest, snapshot] of this.#snapshots) {
      if (this.#size <= this.#budget) break
      if (oldest === key) continue
      this.#snapshots.delete(oldest)
      this.#size -= snapshot.bytes
    }
  }

  #drop(key: string) {
    const previous = this.#snapshots.get(key)
    if (!previous) return
    this.#snapshots.delete(key)
    this.#size -= previous.bytes
  }
}
