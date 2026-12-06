import { describe, expect, test } from 'bun:test'

import {
  EXPERIMENTAL_FEATURE_CATALOG,
  EXPERIMENTAL_FEATURE_IDS,
  EXPERIMENTAL_FEATURES_STORAGE_KEY,
  getExperimentalFeature,
  hasExperimentalFeatures,
  parseExperimentalFeaturesFlag,
  readExperimentalFeaturesEnabled,
  writeExperimentalFeaturesEnabled,
} from '../src/lib/experimental-features'

function createMemoryStorage(initial: Record<string, string> = {}) {
  const map = new Map(Object.entries(initial))
  return {
    getItem: (key: string) => map.get(key) ?? null,
    setItem: (key: string, value: string) => {
      map.set(key, value)
    },
    removeItem: (key: string) => {
      map.delete(key)
    },
    raw: map,
  }
}

describe('experimental features registry and storage', () => {
  test('catalog registers workers and resolves its metadata', () => {
    expect(hasExperimentalFeatures()).toBe(true)
    expect(EXPERIMENTAL_FEATURE_IDS).toContain('workers')
    const workers = getExperimentalFeature('workers')
    expect(workers?.id).toBe('workers')
    expect(workers?.label().trim().length).toBeGreaterThan(0)
    expect(EXPERIMENTAL_FEATURE_IDS.length).toBe(EXPERIMENTAL_FEATURE_CATALOG.length)
  })

  test('defaults to disabled unless stored value is exact "true"', () => {
    expect(parseExperimentalFeaturesFlag(null)).toBe(false)
    expect(parseExperimentalFeaturesFlag(undefined)).toBe(false)
    expect(parseExperimentalFeaturesFlag('')).toBe(false)
    expect(parseExperimentalFeaturesFlag('false')).toBe(false)
    expect(parseExperimentalFeaturesFlag('1')).toBe(false)
    expect(parseExperimentalFeaturesFlag('TRUE')).toBe(false)
    expect(parseExperimentalFeaturesFlag('true')).toBe(true)
  })

  test('reads and writes flag cleanly and removes key when disabled', () => {
    const storage = createMemoryStorage()
    expect(readExperimentalFeaturesEnabled(storage)).toBe(false)

    writeExperimentalFeaturesEnabled(true, storage)
    expect(storage.raw.get(EXPERIMENTAL_FEATURES_STORAGE_KEY)).toBe('true')
    expect(readExperimentalFeaturesEnabled(storage)).toBe(true)

    writeExperimentalFeaturesEnabled(false, storage)
    expect(storage.raw.has(EXPERIMENTAL_FEATURES_STORAGE_KEY)).toBe(false)
    expect(readExperimentalFeaturesEnabled(storage)).toBe(false)
  })

  test('degrades safely when storage is unavailable or throws', () => {
    const throwingStorage = {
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

    expect(readExperimentalFeaturesEnabled(null)).toBe(false)
    expect(readExperimentalFeaturesEnabled(throwingStorage)).toBe(false)
    expect(() => writeExperimentalFeaturesEnabled(true, throwingStorage)).not.toThrow()
    expect(() => writeExperimentalFeaturesEnabled(false, throwingStorage)).not.toThrow()
  })
})
