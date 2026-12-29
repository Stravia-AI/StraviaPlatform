import { PALETTES, resolvePalette } from '@dawnroof/ui/utils/appearance'

// 账号接口仍只接受八个旧键；无账号对应项的松烟和纸面仅保存在本机。
export const palettes = PALETTES.flatMap(({ legacyAlias }) => (legacyAlias ? [legacyAlias] : []))
export { PALETTES, resolvePalette }
export const builtinBackgrounds = ['none', 'winter'] as const

/** 允许上传的自定义背景图片 MIME 类型；不接收 SVG，避免内联脚本风险。 */
export const CUSTOM_BACKGROUND_FORMATS = ['image/png', 'image/jpeg', 'image/webp'] as const
/** 自定义背景上传文件大小上限（10 MiB）。 */
export const CUSTOM_BACKGROUND_MAX_BYTES = 10 * 1024 * 1024
/** 自定义背景重编码后的最长边像素上限，控制解码与持久化开销。 */
export const CUSTOM_BACKGROUND_MAX_EDGE = 2560
/** 解码前允许的源图单边与总像素上限，防范高压缩比图片解压炸弹。 */
export const CUSTOM_BACKGROUND_MAX_SOURCE_EDGE = 12_000
export const CUSTOM_BACKGROUND_MAX_SOURCE_PIXELS = 40_000_000

/** 本机界面配色，与明暗模式无关。 */
export type Palette = (typeof palettes)[number]
/** 内置工作区背景标识。 */
export type BuiltinBackground = (typeof builtinBackgrounds)[number]
/** 本机工作区背景，不替换原生窗口材质。 */
export type Background = BuiltinBackground | 'custom'
export type CustomBackgroundValidationError = 'empty' | 'unsupported_format' | 'too_large'

/** 仅接收本机保存的完整配色标识，未知值回到晨曦。 */
export function parsePalette(value: string | null | undefined): Palette {
  return PALETTES.find((item) => item.id === resolvePalette(value))?.legacyAlias ?? palettes[0]
}

/** 仅接收受控背景标识，不把外部地址或 CSS 片段传入界面。 */
export function parseBackground(value: string | null | undefined): Background {
  if (value === 'custom') return value
  return builtinBackgrounds.find((item) => item === value) ?? builtinBackgrounds[0]
}

/** 校验上传文件类型与体积；通过返回 `null`。 */
export function validateCustomBackgroundFile(file: {
  type: string
  size: number
}): CustomBackgroundValidationError | null {
  if (!Number.isFinite(file.size) || file.size <= 0) return 'empty'
  if (!(CUSTOM_BACKGROUND_FORMATS as readonly string[]).includes(file.type)) return 'unsupported_format'
  if (file.size > CUSTOM_BACKGROUND_MAX_BYTES) return 'too_large'
  return null
}

/** 等比缩放图片尺寸，使最长边不超过 `maxEdge`（不放大原图）。 */
export function computeScaledDimensions(
  width: number,
  height: number,
  maxEdge: number = CUSTOM_BACKGROUND_MAX_EDGE,
): { width: number; height: number } {
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
    return { width: 0, height: 0 }
  }
  const longest = Math.max(width, height)
  if (longest <= maxEdge) return { width: Math.round(width), height: Math.round(height) }
  const scale = maxEdge / longest
  return { width: Math.max(1, Math.round(width * scale)), height: Math.max(1, Math.round(height * scale)) }
}

/** 校验源图尺寸是否在解码安全预算内。 */
export function isWithinSourceDimensionBudget(width: number, height: number): boolean {
  return (
    Number.isFinite(width) &&
    Number.isFinite(height) &&
    width > 0 &&
    height > 0 &&
    width <= CUSTOM_BACKGROUND_MAX_SOURCE_EDGE &&
    height <= CUSTOM_BACKGROUND_MAX_SOURCE_EDGE &&
    width * height <= CUSTOM_BACKGROUND_MAX_SOURCE_PIXELS
  )
}

function readPngDimensions(bytes: Uint8Array, view: DataView): { width: number; height: number } | null {
  if (bytes.length < 24) return null
  if (
    bytes[0] !== 0x89 ||
    bytes[1] !== 0x50 ||
    bytes[2] !== 0x4e ||
    bytes[3] !== 0x47 ||
    bytes[4] !== 0x0d ||
    bytes[5] !== 0x0a ||
    bytes[6] !== 0x1a ||
    bytes[7] !== 0x0a
  ) {
    return null
  }
  if (bytes[12] !== 0x49 || bytes[13] !== 0x48 || bytes[14] !== 0x44 || bytes[15] !== 0x52) return null
  return { width: view.getUint32(16, false), height: view.getUint32(20, false) }
}

function readWebpDimensions(bytes: Uint8Array, view: DataView): { width: number; height: number } | null {
  if (bytes.length < 30) return null
  if (
    bytes[0] !== 0x52 ||
    bytes[1] !== 0x49 ||
    bytes[2] !== 0x46 ||
    bytes[3] !== 0x46 ||
    bytes[8] !== 0x57 ||
    bytes[9] !== 0x45 ||
    bytes[10] !== 0x42 ||
    bytes[11] !== 0x50
  ) {
    return null
  }
  const tag = String.fromCharCode(bytes[12], bytes[13], bytes[14], bytes[15])
  if (tag === 'VP8X') {
    const width = (bytes[24] | (bytes[25] << 8) | (bytes[26] << 16)) + 1
    const height = (bytes[27] | (bytes[28] << 8) | (bytes[29] << 16)) + 1
    return { width, height }
  }
  if (tag === 'VP8L' && bytes[20] === 0x2f) {
    const bits = view.getUint32(21, true)
    return { width: (bits & 0x3fff) + 1, height: ((bits >>> 14) & 0x3fff) + 1 }
  }
  if (tag === 'VP8 ' && bytes[23] === 0x9d && bytes[24] === 0x01 && bytes[25] === 0x2a) {
    return { width: view.getUint16(26, true) & 0x3fff, height: view.getUint16(28, true) & 0x3fff }
  }
  return null
}

function readJpegDimensions(bytes: Uint8Array, view: DataView): { width: number; height: number } | null {
  if (bytes.length < 4 || bytes[0] !== 0xff || bytes[1] !== 0xd8) return null
  let offset = 2
  while (offset + 1 < bytes.length) {
    if (bytes[offset] !== 0xff) return null
    while (offset < bytes.length && bytes[offset] === 0xff) offset += 1
    if (offset >= bytes.length) return null
    const marker = bytes[offset++]
    if (marker === 0xd9 || marker === 0xda) return null
    if (marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)) continue
    if (offset + 2 > bytes.length) return null
    const segmentLength = view.getUint16(offset, false)
    if (segmentLength < 2) return null
    const isSofMarker =
      (marker >= 0xc0 && marker <= 0xc3) ||
      (marker >= 0xc5 && marker <= 0xc7) ||
      (marker >= 0xc9 && marker <= 0xcb) ||
      (marker >= 0xcd && marker <= 0xcf)
    if (isSofMarker) {
      if (offset + 7 > bytes.length) return null
      return { height: view.getUint16(offset + 3, false), width: view.getUint16(offset + 5, false) }
    }
    offset += segmentLength
  }
  return null
}

/** 从 PNG / JPEG / WebP 头部字节读取原始像素尺寸，无法识别时返回 `null`。 */
export function readImageDimensions(bytes: Uint8Array, mimeType: string): { width: number; height: number } | null {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
  switch (mimeType) {
    case 'image/png':
      return readPngDimensions(bytes, view)
    case 'image/webp':
      return readWebpDimensions(bytes, view)
    case 'image/jpeg':
      return readJpegDimensions(bytes, view)
    default:
      return null
  }
}
