import { describe, expect, test } from 'bun:test'
import { boundedHead, boundedTail } from '../src/lib/bounded-text'

describe('bounded text', () => {
  test('never splits a surrogate pair or grapheme at the cut', () => {
    expect(boundedHead('ab😀cd', 3)).toBe('ab')
    expect(boundedTail('ab😀cd', 3)).toBe('cd')
    expect(boundedTail('short', 100)).toBe('short')
  })

  test('boundedTail advances forward to a word or line boundary when the cut splits a word', () => {
    expect(boundedTail('alpha beta gamma', 12)).toBe('beta gamma')
    expect(boundedTail('first line\nsecond line', 14)).toBe('second line')
    // `limit = 16`（maxSkip = 4）：起点刚好落在词边界 `beta` 上时不丢弃完整词；
    // 切到词中且跳过步长在上限内（`eta\n` 共 4 码元）时才向前对齐到下一行起点。
    expect(boundedTail('alpha beta\ngamma delta', 16)).toBe('beta\ngamma delta')
    expect(boundedTail('alpha xbeta\ngamma delta', 15)).toBe('eta\ngamma delta')
    expect(boundedTail('alpha beta\ngamma delta1', 16)).toBe('gamma delta1')
    // 起点已经落在词边界上时不额外丢弃完整词。
    expect(boundedTail('alpha beta', 4)).toBe('beta')
    expect(boundedTail('alpha beta', 5)).toBe(' beta')
  })

  test('boundedTail falls back to grapheme boundary for unspaced tokens, CJK, and trailing whitespace', () => {
    const token = 'https://example.test/very-long-unspaced-segment-1234567890'
    const cutToken = boundedTail(token, 20)
    expect(cutToken.length).toBeLessThanOrEqual(20)
    expect(cutToken).toBe(token.slice(-20))

    const cjk = '这是一段完全没有空格分隔的连续中文输出文本内容'
    const cutCjk = boundedTail(cjk, 8)
    expect(cutCjk.length).toBeLessThanOrEqual(8)
    expect(cutCjk).toBe(cjk.slice(-8))

    // 空白之后没有非空内容时，保留截断后的非空词而不是返回空字符串。
    expect(boundedTail('abcdefgh   ', 6)).toBe('fgh   ')
  })

  test('boundedTail caps forward skip so long CJK/unspaced paragraphs with short trailing lines do not collapse', () => {
    const cjkParagraph = '这是一段连续中文段落没有空格'.repeat(90)
    const withNewline = `${cjkParagraph}\n好`
    const tailNewline = boundedTail(withNewline, 1200)
    expect(tailNewline.length).toBe(1200)
    expect(tailNewline).toBe(withNewline.slice(-1200))

    const withSpaceOk = `${cjkParagraph} OK`
    const tailSpaceOk = boundedTail(withSpaceOk, 1200)
    expect(tailSpaceOk.length).toBe(1200)
    expect(tailSpaceOk).toBe(withSpaceOk.slice(-1200))
  })

  test('boundedTail keeps grapheme cluster intact when combining marks immediately follow whitespace', () => {
    // `limit = 16`（maxSkip = 4）：跳过 `rd `（3 码元）落到紧随空白的组合附加符号 `\u0301`（与前空白同属一个字素簇），
    // 对齐字素簇边界后不会切开空白+组合附加符号，而是安全落到 `next`（总前跳 4 码元）。
    expect(boundedTail('prefixword \u0301next_tail_ok', 16)).toBe('next_tail_ok')
    // 空白后跟常规带附加符号的基字符 `e\u0301` 时，字素簇本身从 `e` 开始，完整保留。
    expect(boundedTail('prefixword e\u0301tail_abcdef', 16)).toBe('e\u0301tail_abcdef')
  })
})
