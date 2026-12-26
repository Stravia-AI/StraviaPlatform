import { writable } from 'svelte/store'
import { parseEnum, readViewState, writeViewState, type StorageLike } from '#lib/view-state-storage.js'

const key = 'stravia.observation.diagnostic-mode'
export type DiagnosticMode = 'simple' | 'professional'

export function createDiagnosticMode(storage?: StorageLike) {
  const saved = readViewState(key, (value) => parseEnum<DiagnosticMode>(value, ['simple', 'professional']), storage)
  const mode = writable<DiagnosticMode>(saved ?? 'simple')
  return {
    subscribe: mode.subscribe,
    set(value: DiagnosticMode) {
      mode.set(value)
      writeViewState(key, value, storage)
    },
  }
}

export const diagnosticMode = createDiagnosticMode()
