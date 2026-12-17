import {
  CUSTOM_BACKGROUND_MAX_EDGE,
  computeScaledDimensions,
  isWithinSourceDimensionBudget,
  readImageDimensions,
} from './appearance.js'

const DATABASE_NAME = 'stravia-appearance'
const DATABASE_VERSION = 1
const BACKGROUNDS_STORE = 'backgrounds'
const CUSTOM_BACKGROUND_KEY = 'custom'

/** 同源窗口的图片变更通知，也是旧版裸 Blob 的版本标记。 */
export const customBackgroundRevKey = 'stravia-custom-background-rev'

/** 每个账号一张自定义图。position 为内容左右偏移（-100…100），highlight 为留白高亮百分比。 */
export interface CustomBackground {
  revision: string
  name: string
  blob: Blob
  position: number
  highlight: number
}

export type CustomBackgroundErrorKind = 'invalid_image' | 'storage_failed'

export class CustomBackgroundError extends Error {
  readonly kind: CustomBackgroundErrorKind

  constructor(kind: CustomBackgroundErrorKind, message: string, cause?: unknown) {
    super(message, { cause })
    this.name = 'CustomBackgroundError'
    this.kind = kind
  }
}

let databasePromise: Promise<IDBDatabase> | undefined

function openDatabase(): Promise<IDBDatabase> {
  if (typeof indexedDB === 'undefined') {
    return Promise.reject(new CustomBackgroundError('storage_failed', 'IndexedDB is unavailable'))
  }
  if (!databasePromise) {
    const { promise, resolve, reject } = Promise.withResolvers<IDBDatabase>()
    const request = indexedDB.open(DATABASE_NAME, DATABASE_VERSION)
    let blocked = false
    request.onupgradeneeded = () => {
      if (!request.result.objectStoreNames.contains(BACKGROUNDS_STORE)) {
        request.result.createObjectStore(BACKGROUNDS_STORE)
      }
    }
    request.onerror = () =>
      reject(new CustomBackgroundError('storage_failed', 'Failed to open appearance storage', request.error))
    request.onblocked = () => {
      blocked = true
      reject(new CustomBackgroundError('storage_failed', 'Appearance storage upgrade is blocked by another window'))
    }
    request.onsuccess = () => {
      const database = request.result
      if (blocked) {
        database.close()
        return
      }
      database.onversionchange = () => {
        database.close()
        databasePromise = undefined
      }
      database.onclose = () => {
        databasePromise = undefined
      }
      resolve(database)
    }
    databasePromise = promise.catch((error: unknown) => {
      databasePromise = undefined
      throw error
    })
  }
  return databasePromise
}

function canvasToBlob(canvas: HTMLCanvasElement, type: string, quality?: number): Promise<Blob | null> {
  const { promise, resolve } = Promise.withResolvers<Blob | null>()
  canvas.toBlob((blob) => resolve(blob), type, quality)
  return promise
}

/**
 * Decodes, bounds dimensions, and re-encodes an uploaded image into a sanitized raster Blob.
 * Re-encoding through canvas strips EXIF metadata, normalizes orientation, and caps memory use.
 */
const HEADER_INSPECTION_BYTES = 256 * 1024

export async function encodeCustomBackground(file: File): Promise<Blob> {
  try {
    const headerBytes = new Uint8Array(await file.slice(0, HEADER_INSPECTION_BYTES).arrayBuffer())
    const headerDimensions = readImageDimensions(headerBytes, file.type)
    if (headerDimensions && !isWithinSourceDimensionBudget(headerDimensions.width, headerDimensions.height)) {
      throw new CustomBackgroundError('invalid_image', 'Image dimensions exceed safe decoding limit')
    }
  } catch (cause) {
    if (cause instanceof CustomBackgroundError) throw cause
    throw new CustomBackgroundError('invalid_image', 'Could not inspect image header', cause)
  }

  let bitmap: ImageBitmap
  try {
    bitmap = await createImageBitmap(file)
  } catch (cause) {
    throw new CustomBackgroundError('invalid_image', 'Could not decode image file', cause)
  }
  try {
    if (!isWithinSourceDimensionBudget(bitmap.width, bitmap.height)) {
      throw new CustomBackgroundError('invalid_image', 'Image dimensions exceed safe decoding limit')
    }
    const { width, height } = computeScaledDimensions(bitmap.width, bitmap.height, CUSTOM_BACKGROUND_MAX_EDGE)
    if (width <= 0 || height <= 0) {
      throw new CustomBackgroundError('invalid_image', 'Image has invalid dimensions')
    }
    const canvas = document.createElement('canvas')
    canvas.width = width
    canvas.height = height
    const context = canvas.getContext('2d')
    if (!context) {
      throw new CustomBackgroundError('invalid_image', 'Canvas 2D context is unavailable')
    }
    context.imageSmoothingQuality = 'high'
    context.drawImage(bitmap, 0, 0, width, height)

    const webp = await canvasToBlob(canvas, 'image/webp', 0.88)
    if (webp && webp.size > 0 && webp.type === 'image/webp') return webp

    const jpeg = await canvasToBlob(canvas, 'image/jpeg', 0.9)
    if (jpeg && jpeg.size > 0 && jpeg.type === 'image/jpeg') return jpeg

    const png = await canvasToBlob(canvas, 'image/png')
    if (png && png.size > 0) return png

    throw new CustomBackgroundError('invalid_image', 'Image encoding produced empty output')
  } finally {
    bitmap.close()
  }
}

/** 为本机背景生成唯一版本号，非安全上下文中也能工作。 */
export function backgroundRevision(): string {
  return typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
    ? crypto.randomUUID()
    : `${Date.now()}-${Math.random().toString(36).slice(2)}`
}

function readBackground(value: unknown): CustomBackground | null {
  if (!value || typeof value !== 'object') return null
  // 旧图只在用户保存编辑时原位升级，避免配额不足导致连预览和删除都不可用。
  if (value instanceof Blob) {
    if (!value.size) return null
    let revision = 'legacy:'
    try {
      revision += localStorage.getItem(customBackgroundRevKey) ?? ''
    } catch {
      // 禁止读取偏好时，仍可使用 IndexedDB 中的旧图。
    }
    return { revision, blob: value, name: '', position: 0, highlight: 100 }
  }
  const { revision, name, blob, position, highlight } = value as Partial<CustomBackground>
  if (typeof revision !== 'string' || typeof name !== 'string' || !(blob instanceof Blob) || !blob.size) return null
  return {
    revision,
    name,
    blob,
    position: typeof position === 'number' && Math.abs(position) <= 100 ? position : 0,
    highlight: typeof highlight === 'number' && highlight >= 0 && highlight <= 100 ? highlight : 100,
  }
}

/** 账号缓存与未上传的旧图分开标记。旧版单图只归属首次接管的账号，不能被第二个账号读取。 */
export async function loadCustomBackground(
  owner: string,
): Promise<{ item: CustomBackground; localOnly: boolean } | null> {
  if (typeof indexedDB === 'undefined') return null
  const database = await openDatabase()
  const { promise, resolve, reject } = Promise.withResolvers<{ item: CustomBackground; localOnly: boolean } | null>()
  const transaction = database.transaction(BACKGROUNDS_STORE, 'readwrite')
  const store = transaction.objectStore(BACKGROUNDS_STORE)
  const key = [CUSTOM_BACKGROUND_KEY, owner]
  const lookup = store.get(key) as IDBRequest<unknown>
  let cached: { item: CustomBackground; localOnly: boolean } | null = null
  lookup.onsuccess = () => {
    const value = lookup.result
    const item = readBackground(value)
    if (item && value && typeof value === 'object') {
      cached = { item, localOnly: 'localOnly' in value && value.localOnly === true }
      return
    }
    const legacy = store.get(CUSTOM_BACKGROUND_KEY)
    legacy.onsuccess = () => {
      const item = readBackground(legacy.result)
      if (!item) return
      cached = { item, localOnly: true }
      store.put({ ...item, localOnly: true }, key)
      store.delete(CUSTOM_BACKGROUND_KEY)
    }
  }
  transaction.oncomplete = () => resolve(cached)
  transaction.onabort = () =>
    reject(new CustomBackgroundError('storage_failed', 'Background read aborted', transaction.error))
  return promise
}

/** 仅缓存已提交的版本；命中时仍以账号返回的版本为准。 */
export async function cacheCustomBackground(owner: string, next: CustomBackground | null): Promise<void> {
  const database = await openDatabase()
  const { promise, resolve, reject } = Promise.withResolvers<void>()
  const transaction = database.transaction(BACKGROUNDS_STORE, 'readwrite')
  const store = transaction.objectStore(BACKGROUNDS_STORE)
  const key = [CUSTOM_BACKGROUND_KEY, owner]
  if (next) store.put(next, key)
  else store.delete(key)
  transaction.oncomplete = () => resolve()
  transaction.onabort = () =>
    reject(new CustomBackgroundError('storage_failed', 'Background cache write aborted', transaction.error))
  return promise
}
