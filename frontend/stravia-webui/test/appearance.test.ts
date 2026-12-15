import { describe, expect, test } from 'bun:test'

import { parseBackground, parsePalette } from '../src/lib/appearance'

describe('local appearance preferences', () => {
  test('restores palette and background independently when one preference is stale', () => {
    expect(parsePalette('teal')).toBe('teal')
    expect(parseBackground('teal')).toBe('none')
    expect(parsePalette('winter')).toBe('steel')
    expect(parseBackground('winter')).toBe('winter')
  })

  test('rejects missing, inherited, removed, malformed and non-bundled values', () => {
    for (const value of [
      null,
      undefined,
      '',
      'solid',
      'dots',
      'cadence',
      'constructor',
      '__proto__',
      'iris ',
      'DOTS',
      'url(https://example.org)',
    ]) {
      expect(parsePalette(value)).toBe('steel')
      expect(parseBackground(value)).toBe('none')
    }
  })
})
