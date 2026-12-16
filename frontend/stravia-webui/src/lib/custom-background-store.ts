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

/** Reads the persisted custom background Blob from IndexedDB, or `null` if absent/unavailable. */
export async function loadCustomBackground(): Promise<Blob | null> {
  if (typeof indexedDB === 'undefined') return null
  const database = await openDatabase()
  const { promise, resolve, reject } = Promise.withResolvers<Blob | null>()
  const transaction = database.transaction(BACKGROUNDS_STORE, 'readonly')
  const lookup = transaction.objectStore(BACKGROUNDS_STORE).get(CUSTOM_BACKGROUND_KEY) as IDBRequest<unknown>
  transaction.oncomplete = () => {
    const value = lookup.result
    resolve(value instanceof Blob && value.size > 0 ? value : null)
  }
  transaction.onabort = () =>
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage read aborted', transaction.error))
  transaction.onerror = () =>
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage read failed', transaction.error))
  return promise
}

/** Persists the encoded custom background Blob in IndexedDB. */
export async function saveCustomBackground(blob: Blob): Promise<void> {
  const database = await openDatabase()
  const { promise, resolve, reject } = Promise.withResolvers<void>()
  const transaction = database.transaction(BACKGROUNDS_STORE, 'readwrite')
  transaction.oncomplete = () => resolve()
  transaction.onabort = () =>
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage write aborted', transaction.error))
  transaction.onerror = () =>
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage write failed', transaction.error))
  try {
    transaction.objectStore(BACKGROUNDS_STORE).put(blob, CUSTOM_BACKGROUND_KEY)
  } catch (cause) {
    transaction.abort()
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage write threw', cause))
  }
  return promise
}

/** Removes any stored custom background Blob from IndexedDB. */
export async function deleteCustomBackground(): Promise<void> {
  if (typeof indexedDB === 'undefined') return
  const database = await openDatabase()
  const { promise, resolve, reject } = Promise.withResolvers<void>()
  const transaction = database.transaction(BACKGROUNDS_STORE, 'readwrite')
  transaction.oncomplete = () => resolve()
  transaction.onabort = () =>
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage delete aborted', transaction.error))
  transaction.onerror = () =>
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage delete failed', transaction.error))
  try {
    transaction.objectStore(BACKGROUNDS_STORE).delete(CUSTOM_BACKGROUND_KEY)
  } catch (cause) {
    transaction.abort()
    reject(new CustomBackgroundError('storage_failed', 'Appearance storage delete threw', cause))
  }
  return promise
}
