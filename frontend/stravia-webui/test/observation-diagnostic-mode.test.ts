import { expect, test } from 'bun:test'
import { get } from 'svelte/store'
import { createDiagnosticMode } from '../src/lib/observation-diagnostic-mode'

test('diagnostic mode defaults to simple, survives reloads and tolerates unavailable storage', () => {
  expect(get(createDiagnosticMode())).toBe('simple')
  const values = new Map<string, string>()
  const storage = {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => values.set(key, value),
    removeItem: (key: string) => values.delete(key),
  }
  const mode = createDiagnosticMode(storage)
  mode.set('professional')
  expect(get(createDiagnosticMode(storage))).toBe('professional')
  mode.set('simple')
  expect(get(createDiagnosticMode(storage))).toBe('simple')
  const blocked = createDiagnosticMode({
    ...storage,
    getItem() {
      throw new Error('blocked')
    },
    setItem() {
      throw new Error('blocked')
    },
  })
  expect(get(blocked)).toBe('simple')
  blocked.set('professional')
  expect(get(blocked)).toBe('professional')
})
