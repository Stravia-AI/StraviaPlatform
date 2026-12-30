import { describe, expect, test } from 'bun:test'
import {
  CONTENTS_REQUEST_LIMIT,
  ObservationContents,
  contentRefsKey,
  weakEtagsMatch,
} from '../src/lib/observation-contents'
import type { ObservationContent, ObservationContentsResponse } from '../src/lib/types/observation'

function text(id: number, body: string): ObservationContent {
  return { content_id: id, format: 'text', raw_len: body.length, body }
}

/**
 * 模拟带 ETag 的内容端点：`version` 代表凭据映射版本，`bodies` 缺失的 id 不返回。
 * ETag 取自「版本 + 返回的 id/正文」，与服务端「映射版本 + 返回正文摘要」同构；
 * `If-None-Match` 与当前 ETag 相同才应答 304。
 */
function server(bodies: Map<number, ObservationContent>) {
  const state = { version: 1, bodies }
  const calls: Array<{ ids: number[]; etag: string | null }> = []
  const fetcher = (
    _interactions: string[],
    ids: number[],
    etag: string | null,
  ): Promise<ObservationContentsResponse> => {
    calls.push({ ids, etag })
    const contents = ids.flatMap((id) => (state.bodies.has(id) ? [state.bodies.get(id)!] : []))
    const current = `"v${state.version}:${JSON.stringify(contents)}"`
    if (etag === current) return Promise.resolve({ status: 'not-modified' })
    return Promise.resolve({ status: 'modified', etag: current, contents })
  }
  return { state, calls, fetcher }
}

const ref = (content_id: number) => ({ content_id, raw_len: 1 })

describe('observation contents', () => {
  test('splits 65 interactions and deduplicates shared ids within each batch', async () => {
    const batches: string[][] = []
    const contents = new ObservationContents((interactions, ids) => {
      batches.push(interactions)
      expect(ids).toEqual([1])
      return Promise.resolve({ status: 'modified', etag: null, contents: [text(1, 'shared')] })
    })
    const interactions = Array.from({ length: 65 }, (_, index) => `i${index}`)
    const values = await Promise.all(interactions.map((id) => contents.read(id, [ref(1)], '')))
    expect(values).toEqual(interactions.map(() => 'shared'))
    expect(batches.map((batch) => batch.length)).toEqual([64, 1])
    expect(batches.flat().sort()).toEqual(interactions.sort())
  })

  test('keeps in-flight readers, previews and 304 validators scoped to interactions', async () => {
    const first = Promise.withResolvers<ObservationContentsResponse>()
    const calls: Array<[string[], string | null]> = []
    const contents = new ObservationContents((interactions, _ids, etag) => {
      calls.push([interactions, etag])
      if (calls.length === 1) return first.promise
      if (etag) return Promise.resolve({ status: 'not-modified' })
      return Promise.resolve({ status: 'modified', contents: [], etag: 'empty' })
    })
    const options = { separator: '', edge: 'head', limit: 10 } as const
    const pending = contents.preview('a', [ref(1)], options)
    await Promise.resolve()
    const other = contents.preview('b', [ref(1)], options)
    first.resolve({ status: 'modified', contents: [text(1, 'a')], etag: 'visible' })
    expect(await Promise.all([pending, other])).toEqual(['a', ''])
    expect(contents.peekPreview('a', [ref(1)], options)).toBe('a')
    expect(contents.peekPreview('b', [ref(1)], options)).toBe('')
    expect(await contents.read('a', [ref(1)], '')).toBe('a')
    expect(await contents.read('b', [ref(1)], '')).toBe('')
    expect(calls).toEqual([
      [['a'], null],
      [['b'], null],
      [['a'], 'visible'],
      [['b'], 'empty'],
    ])
  })

  test('bounds encoded query length even with long ids', async () => {
    const requested: number[] = []
    const contents = new ObservationContents((interactions, ids) => {
      const query = new URLSearchParams({
        interaction_ids: interactions.join(','),
        ids: ids.join(','),
        project_id: 'team',
      })
      expect(`/api/v1/observations/contents?${query}`.length).toBeLessThan(4500)
      requested.push(...ids)
      return Promise.resolve({ status: 'modified', contents: [], etag: null })
    })
    const ids = Array.from({ length: 256 }, (_, index) => Number.MAX_SAFE_INTEGER - index)
    await Promise.all(
      ids.map((id, index) => contents.load(`interaction-${String(index % 64).padStart(32, '0')}`, [id])),
    )
    expect(requested).toEqual(ids.toReversed())
  })

  test('a denial evicts previews, validators and concurrent late bodies', async () => {
    const late = Promise.withResolvers<ObservationContentsResponse>()
    const options = { separator: '', edge: 'head', limit: 10 } as const
    let denied = false
    const contents = new ObservationContents(async (_interactions, ids, etag) => {
      if (ids[0] === 2) return late.promise
      if (denied) throw Object.assign(new Error('denied'), { status: 403 })
      expect(etag).toBeNull()
      return { status: 'modified', contents: [text(1, 'visible')], etag: 'v1' }
    })
    expect(await contents.preview('i1', [ref(1)], options)).toBe('visible')
    const pending = contents.read('i1', [ref(2)], '')
    await Promise.resolve()
    denied = true
    expect(await contents.load('i1', [1]).catch((error: unknown) => error)).toMatchObject({ status: 403 })
    expect(contents.peekPreview('i1', [ref(1)], options)).toBeNull()
    late.resolve({ status: 'modified', contents: [text(2, 'late')], etag: 'v2' })
    expect(await pending.catch((error: unknown) => error)).toMatchObject({ message: 'Observation scope closed' })
    denied = false
    expect(await contents.preview('i1', [ref(1)], options)).toBe('visible')
  })
  test('clearing before the flush rejects only the old reader and releases the same id immediately', async () => {
    const { calls, fetcher } = server(new Map([[1, text(1, 'fresh')]]))
    const contents = new ObservationContents(fetcher)
    const old = contents.load('i1', [1]).catch((error: unknown) => error)
    contents.clear()
    const fresh = contents.read('i1', [ref(1)], '')
    expect(await old).toMatchObject({ message: 'Observation scope closed' })
    expect(await fresh).toBe('fresh')
    expect(calls).toEqual([{ ids: [1], etag: null }])
  })

  test('authentication before flush migrates and shares a pending request', async () => {
    const { calls, fetcher } = server(new Map([[1, text(1, 'renewed')]]))
    const contents = new ObservationContents(fetcher)
    const first = contents.read('i1', [ref(1)], '')
    contents.refreshAuthentication()
    const second = contents.read('i1', [ref(1)], '')
    expect(await Promise.all([first, second])).toEqual(['renewed', 'renewed'])
    expect(calls).toEqual([{ ids: [1], etag: null }])
  })

  test('batches concurrent reads into one sorted request', async () => {
    const { calls, fetcher } = server(new Map([1, 2, 3].map((id) => [id, text(id, `t${id}`)])))
    const contents = new ObservationContents(fetcher)
    const [a, b] = await Promise.all([
      contents.read('i1', [ref(3), ref(1)], '\n'),
      contents.read('i1', [ref(2), ref(3)], '\n'),
    ])
    expect(a).toBe('t3\nt1')
    expect(b).toBe('t2\nt3')
    expect(calls).toEqual([{ ids: [1, 2, 3], etag: null }])
  })

  test('shares an in-flight request instead of asking again', async () => {
    const { calls, fetcher } = server(new Map([[1, text(1, 'a')]]))
    const contents = new ObservationContents(fetcher)
    const first = contents.read('i1', [ref(1)], '')
    await Promise.resolve()
    const second = contents.read('i1', [ref(1)], '')
    expect(await Promise.all([first, second])).toEqual(['a', 'a'])
    expect(calls).toHaveLength(1)
  })

  test('revalidates with the stored ETag and reuses the cached bodies on 304', async () => {
    const { calls, fetcher } = server(new Map([1, 2].map((id) => [id, text(id, `t${id}`)])))
    const contents = new ObservationContents(fetcher)
    expect(await contents.read('i1', [ref(1), ref(2)], '|')).toBe('t1|t2')
    expect(await contents.read('i1', [ref(2), ref(1)], '|')).toBe('t2|t1')
    expect(calls).toHaveLength(2)
    expect(calls[0].etag).toBeNull()
    expect(calls[1].etag).toBe(`"v1:${JSON.stringify([text(1, 't1'), text(2, 't2')])}"`)
  })

  test('shows the re-masked body after the credential mapping changes', async () => {
    const { state, calls, fetcher } = server(new Map([[1, text(1, 'token sk-secret')]]))
    const contents = new ObservationContents(fetcher)
    expect(await contents.read('i1', [ref(1)], '')).toBe('token sk-secret')
    state.version = 2
    state.bodies = new Map([[1, text(1, 'token ***')]])
    expect(await contents.read('i1', [ref(1)], '')).toBe('token ***')
    expect(await contents.read('i1', [ref(1)], '')).toBe('token ***')
    expect(calls.map((call) => call.etag === null)).toEqual([true, false, false])
  })

  test('does not remember a missing id: it is asked again and shows once visible', async () => {
    const { state, calls, fetcher } = server(new Map([[1, text(1, 'a')]]))
    const contents = new ObservationContents(fetcher)
    expect(await contents.read('i1', [ref(1), ref(9)], '\n')).toBe('a')
    expect((await contents.load('i1', [9])).get(9)).toBeNull()
    state.bodies.set(9, text(9, 'late'))
    expect(await contents.read('i1', [ref(1), ref(9)], '\n')).toBe('a\nlate')
    expect(await contents.read('i1', [ref(9)], '')).toBe('late')
    expect(calls.map((call) => call.ids)).toEqual([[1, 9], [9], [1, 9], [9]])
  })

  test('keeps separate validators per request key, never across batch compositions', async () => {
    const { calls, fetcher } = server(new Map([1, 2, 3].map((id) => [id, text(id, `t${id}`)])))
    const contents = new ObservationContents(fetcher)
    await contents.load('i1', [1, 2, 3])
    await contents.load('i1', [1])
    expect(calls.map((call) => call.etag === null)).toEqual([true, true])
  })

  test('joins json units compactly and skips missing ids', async () => {
    const { fetcher } = server(
      new Map<number, ObservationContent>([
        [1, text(1, 'a')],
        [2, { content_id: 2, format: 'json', raw_len: 7, body: { k: 1 } }],
      ]),
    )
    expect(await new ObservationContents(fetcher).read('i1', [ref(1), ref(9), ref(2)], '\n\n')).toBe('a\n\n{"k":1}')
  })

  test('splits requests above the server id limit', async () => {
    const ids = Array.from({ length: CONTENTS_REQUEST_LIMIT + 5 }, (_, index) => index + 1)
    const { calls, fetcher } = server(new Map(ids.map((id) => [id, text(id, 'x')])))
    await new ObservationContents(fetcher).load('i1', ids)
    expect(calls.map((call) => call.ids.length)).toEqual([CONTENTS_REQUEST_LIMIT, 5])
  })

  test('a concurrent LRU eviction during validation fetches the missing body without a validator', async () => {
    const validation = Promise.withResolvers<ObservationContentsResponse>()
    const calls: Array<[number, string | null]> = []
    const contents = new ObservationContents((_interactions, [id], etag) => {
      calls.push([id, etag])
      if (etag) return validation.promise
      return Promise.resolve({
        status: 'modified',
        etag: `v${id}`,
        contents: [text(id, calls.length === 1 ? 'old' : 'fresh')],
      })
    }, 300)
    await contents.load('i1', [1])
    const pending = contents.read('i1', [ref(1)], '')
    await Promise.resolve()
    await contents.load('i1', [2])
    validation.resolve({ status: 'not-modified' })
    expect(await pending).toBe('fresh')
    expect(calls).toEqual([
      [1, null],
      [1, 'v1'],
      [2, null],
      [1, null],
    ])
  })

  test('evicts the least recently used snapshot beyond the byte budget', async () => {
    // 每份正文 1000 字节、预算 3000：两份快照放得下，三份放不下（固定开销远小于 500 的余量）。
    const big = (id: number): ObservationContent => ({ ...text(id, 'abcd'), raw_len: 1000 })
    const { calls, fetcher } = server(new Map([1, 2, 3].map((id) => [id, big(id)])))
    const contents = new ObservationContents(fetcher, 3000)
    await contents.load('i1', [1])
    await contents.load('i1', [2])
    await contents.load('i1', [3]) // 淘汰最久未用的 1
    await contents.load('i1', [2]) // 仍在缓存：带验证器
    await contents.load('i1', [1]) // 已被淘汰：无验证器
    expect(calls.map((call) => call.etag === null)).toEqual([true, true, true, false, true])
  })

  test('a failed request rejects its readers and is retried by the next read', async () => {
    let fail = true
    const contents = new ObservationContents((_interactions, ids) =>
      fail
        ? Promise.reject(new Error('offline'))
        : Promise.resolve({ status: 'modified', etag: '"e"', contents: ids.map((id) => text(id, 'ok')) }),
    )
    const error = await contents.read('i1', [ref(1)], '').then(
      () => null,
      (reason: unknown) => reason,
    )
    expect(error).toEqual(new Error('offline'))
    fail = false
    expect(await contents.read('i1', [ref(1)], '')).toBe('ok')
  })

  test('weakEtagsMatch follows RFC 9110 weak comparison for strong and weak entity tags', () => {
    expect(weakEtagsMatch('"etag-abc"', '"etag-abc"')).toBe(true)
    expect(weakEtagsMatch('"etag-abc"', 'W/"etag-abc"')).toBe(true)
    expect(weakEtagsMatch('W/"etag-abc"', '"etag-abc"')).toBe(true)
    expect(weakEtagsMatch('W/"etag-abc"', 'W/"etag-abc"')).toBe(true)
    expect(weakEtagsMatch('  W/"etag-abc"  ', ' "etag-abc" ')).toBe(true)
    expect(weakEtagsMatch('""', 'W/""')).toBe(true)
    expect(weakEtagsMatch('"etag-abc"', '"etag-def"')).toBe(false)
    expect(weakEtagsMatch('W/"etag-abc"', 'W/"etag-def"')).toBe(false)
    expect(weakEtagsMatch('w/"etag-abc"', '"etag-abc"')).toBe(false)
    // RFC 9110 §8.8.3：W/ 与实体标签之间不允许有空白，标签内不允许引号、空格或控制字符。
    expect(weakEtagsMatch('W/ "etag-abc"', '"etag-abc"')).toBe(false)
    expect(weakEtagsMatch('W/\t"etag-abc"', '"etag-abc"')).toBe(false)
    expect(weakEtagsMatch('"etag"abc"', '"etag"abc"')).toBe(false)
    expect(weakEtagsMatch('"etag abc"', '"etag abc"')).toBe(false)
    expect(weakEtagsMatch('"etag\u0007abc"', '"etag\u0007abc"')).toBe(false)
    expect(weakEtagsMatch(null, '"etag-abc"')).toBe(false)
    expect(weakEtagsMatch('"etag-abc"', null)).toBe(false)
    expect(weakEtagsMatch('', '')).toBe(false)
    expect(weakEtagsMatch('etag-abc', 'etag-abc')).toBe(false)
  })

  test('rejects a 304 that answers a request without a validator', async () => {
    const contents = new ObservationContents(() => Promise.resolve({ status: 'not-modified' }))
    const error = await contents.read('i1', [ref(1)], '').then(
      () => null,
      (reason: unknown) => reason,
    )
    expect(String(error)).toContain('304')
  })

  test('a response without an ETag is not cached for validation', async () => {
    const calls: Array<string | null> = []
    const contents = new ObservationContents((_interactions, ids, etag) => {
      calls.push(etag)
      return Promise.resolve({ status: 'modified', etag: null, contents: ids.map((id) => text(id, 'x')) })
    })
    await contents.read('i1', [ref(1)], '')
    await contents.read('i1', [ref(1)], '')
    expect(calls).toEqual([null, null])
  })

  test('preview reads only the references next to the requested edge', async () => {
    const { calls, fetcher } = server(
      new Map(Array.from({ length: 40 }, (_, index) => [index + 1, text(index + 1, `chunk-${index + 1}`)])),
    )
    const contents = new ObservationContents(fetcher)
    const refs = Array.from({ length: 40 }, (_, index) => ref(index + 1))
    expect(await contents.preview('i1', refs, { separator: '\n', edge: 'head', limit: 12 })).toBe('chunk-1\nchun')
    // limit=12 时最大前跳为 3，而跳过 `-39\n` 需要 4 个码元，因此受上限保护回退字素边界保留 `-39\nchunk-40`。
    expect(await contents.preview('i1', refs, { separator: '\n', edge: 'tail', limit: 12 })).toBe(
      'chunk-39\nchunk-40'.slice(-12),
    )
    // 每个方向只发一次请求，只含靠近该边缘的引用，不读取中间部分。
    expect(calls).toHaveLength(2)
    const [head, tail] = calls.map((call) => call.ids)
    expect(head.length).toBeLessThan(20)
    expect(Math.max(...head)).toBeLessThan(20)
    expect(tail.length).toBeLessThan(20)
    expect(Math.min(...tail)).toBeGreaterThan(20)
    expect(head).toContain(1)
    expect(tail).toContain(40)
  })

  test('preview keeps reading further windows until it has enough text', async () => {
    const { calls, fetcher } = server(
      new Map(Array.from({ length: 40 }, (_, index) => [index + 1, text(index + 1, 'x')])),
    )
    const refs = Array.from({ length: 40 }, (_, index) => ref(index + 1))
    const preview = await new ObservationContents(fetcher).preview('i1', refs, {
      separator: '',
      edge: 'head',
      limit: 30,
    })
    expect(preview).toBe('x'.repeat(30))
    expect(calls.length).toBeGreaterThan(1)
    // 窗口按顺序向后推进，已读的 id 不重复请求。
    const asked = calls.flatMap((call) => call.ids)
    expect(new Set(asked).size).toBe(asked.length)
  })

  test('peekPreview returns cached preview synchronously and updates after revalidation', async () => {
    const store = new Map([[1, text(1, 'hello world')]])
    const { state, fetcher } = server(store)
    const contents = new ObservationContents(fetcher)
    const refs = [ref(1)]
    const options = { separator: '\n', edge: 'head' as const, limit: 20 }
    expect(contents.peekPreview('i1', refs, options)).toBeNull()
    expect(await contents.preview('i1', refs, options)).toBe('hello world')
    expect(contents.peekPreview('i1', refs, options)).toBe('hello world')

    // 凭据映射变化后，再次 preview 校验并刷新缓存。
    store.set(1, text(1, 'hello [REDACTED]'))
    state.version += 1
    expect(await contents.preview('i1', refs, options)).toBe('hello [REDACTED]')
    expect(contents.peekPreview('i1', refs, options)).toBe('hello [REDACTED]')
  })
})

describe('content refs key', () => {
  test('is the ordered content id sequence', () => {
    expect(contentRefsKey({ refs: [ref(3), ref(1)] })).toBe('3,1')
    expect(contentRefsKey({ refs: [] })).toBe('')
  })
})
