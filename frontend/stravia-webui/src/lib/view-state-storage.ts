import type { ColumnFiltersState, SortingState } from '@tanstack/svelte-table'

const VIEW_STATE_VERSION = 1

export interface StorageLike {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
  removeItem(key: string): void
}

function resolveStorage(storage?: StorageLike): StorageLike | undefined {
  if (storage) return storage
  if (typeof window === 'undefined') return undefined
  try {
    return window.localStorage
  } catch {
    return undefined
  }
}

export function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

export function parseString(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined
}

export function parseFiniteNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined
}

export function parseBoolean(value: unknown): boolean | undefined {
  return typeof value === 'boolean' ? value : undefined
}

export function parseEnum<T extends string>(value: unknown, allowed: readonly T[]): T | undefined {
  return typeof value === 'string' && (allowed as readonly string[]).includes(value) ? (value as T) : undefined
}

export function parseSortingState(value: unknown, allowedIds?: readonly string[]): SortingState | undefined {
  if (!Array.isArray(value)) return undefined
  const result: SortingState = []
  for (const entry of value) {
    if (!isPlainObject(entry) || typeof entry.id !== 'string' || typeof entry.desc !== 'boolean') return undefined
    if (allowedIds && !allowedIds.includes(entry.id)) continue
    result.push({ id: entry.id, desc: entry.desc })
  }
  return result
}

export function parseColumnFiltersState(
  value: unknown,
  allowedIds?: readonly string[],
): ColumnFiltersState | undefined {
  if (!Array.isArray(value)) return undefined
  const result: ColumnFiltersState = []
  for (const entry of value) {
    if (!isPlainObject(entry) || typeof entry.id !== 'string' || !('value' in entry)) return undefined
    if (allowedIds && !allowedIds.includes(entry.id)) continue
    result.push({ id: entry.id, value: entry.value })
  }
  return result
}

/**
 * 读取版本化的本地视图状态（筛选、排序、时间窗口等）。
 * 在 SSR、无痕/禁用存储、JSON 损坏或版本不匹配时静默回退到 undefined。
 */
export function readViewState<T>(
  key: string,
  parse: (state: unknown) => T | undefined,
  storage?: StorageLike,
): T | undefined {
  const target = resolveStorage(storage)
  if (!target) return undefined
  try {
    const raw = target.getItem(key)
    if (!raw) return undefined
    const envelope = JSON.parse(raw) as { version?: unknown; state?: unknown }
    if (!isPlainObject(envelope) || envelope.version !== VIEW_STATE_VERSION) return undefined
    return parse(envelope.state)
  } catch {
    return undefined
  }
}

/** 写入版本化的本地视图状态；存储不可用或配额满时忽略。 */
export function writeViewState<T>(key: string, state: T, storage?: StorageLike): void {
  const target = resolveStorage(storage)
  if (!target) return
  try {
    target.setItem(key, JSON.stringify({ version: VIEW_STATE_VERSION, state }))
  } catch {
    // 浏览器禁用存储或配额不足时不影响页面正常使用。
  }
}
