import { describe, expect, test } from 'bun:test'

import {
  isPlainObject,
  parseBoolean,
  parseColumnFiltersState,
  parseEnum,
  parseFiniteNumber,
  parseSortingState,
  parseString,
  readViewState,
  writeViewState,
  type StorageLike,
} from '../src/lib/view-state-storage'

function memoryStorage(initial: Record<string, string> = {}): StorageLike {
  const data = new Map(Object.entries(initial))
  return {
    getItem: (key) => data.get(key) ?? null,
    setItem: (key, value) => {
      data.set(key, value)
    },
    removeItem: (key) => {
      data.delete(key)
    },
  }
}

describe('view-state-storage', () => {
  test('writes and reads versioned view state', () => {
    const storage = memoryStorage()
    writeViewState('stravia:test:v1', { query: 'gpt', limit: 25 }, storage)

    const restored = readViewState(
      'stravia:test:v1',
      (state) => {
        if (!isPlainObject(state)) return undefined
        return { query: parseString(state.query) ?? '', limit: parseFiniteNumber(state.limit) ?? 10 }
      },
      storage,
    )

    expect(restored).toEqual({ query: 'gpt', limit: 25 })
  })

  test('rejects corrupted JSON, wrong envelope version, and throwing storage', () => {
    const storage = memoryStorage({
      corrupt: '{not-json',
      wrongVersion: JSON.stringify({ version: 2, state: { ok: true } }),
      nonObject: JSON.stringify('hello'),
    })

    expect(readViewState('corrupt', (s) => s, storage)).toBeUndefined()
    expect(readViewState('wrongVersion', (s) => s, storage)).toBeUndefined()
    expect(readViewState('nonObject', (s) => s, storage)).toBeUndefined()
    expect(readViewState('missing', (s) => s, storage)).toBeUndefined()

    const throwing: StorageLike = {
      getItem: () => {
        throw new Error('denied')
      },
      setItem: () => {
        throw new Error('quota')
      },
      removeItem: () => {
        throw new Error('denied')
      },
    }
    expect(() => writeViewState('k', { a: 1 }, throwing)).not.toThrow()
    expect(readViewState('k', (s) => s, throwing)).toBeUndefined()
  })

  test('validates sorting, column filters, enums, and primitives', () => {
    expect(
      parseSortingState(
        [
          { id: 'cost', desc: true },
          { id: 'unknown', desc: false },
        ],
        ['cost'],
      ),
    ).toEqual([{ id: 'cost', desc: true }])
    expect(parseSortingState([{ id: 'cost', desc: 'yes' }])).toBeUndefined()
    expect(parseSortingState('invalid')).toBeUndefined()

    expect(
      parseColumnFiltersState(
        [
          { id: 'availability', value: 'available' },
          { id: 'drop', value: 1 },
        ],
        ['availability'],
      ),
    ).toEqual([{ id: 'availability', value: 'available' }])
    expect(parseColumnFiltersState([{ id: 123, value: 'x' }])).toBeUndefined()

    expect(parseEnum('used', ['remaining', 'used'] as const)).toBe('used')
    expect(parseEnum('other', ['remaining', 'used'] as const)).toBeUndefined()
    expect(parseBoolean(true)).toBe(true)
    expect(parseBoolean('true')).toBeUndefined()
    expect(parseFiniteNumber(Number.NaN)).toBeUndefined()
  })
})
