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
    expect(boundedTail('alpha beta\ngamma delta', 15)).toBe('gamma delta')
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
})
