export const DEVICE_CODE_SEGMENT_LENGTH = 5
export const DEVICE_CODE_LENGTH = DEVICE_CODE_SEGMENT_LENGTH * 2

export type CliAuthorizePhase = 'consent' | 'verify' | 'device-authorize' | 'authorize'
export type CliAuthorizeFailureKind = 'invalid-code' | 'unauthenticated' | 'expired' | 'failed'

export interface DeviceCodeEditOptions {
  selectionStart?: number | null
  inputType?: string | null
}

export interface DeviceCodeEditResult {
  value: string
  caret: number
}

const CODE_PREFIX_PATTERN = /^\s*code\s*[:：]\s*/i

function stripCodePrefix(raw: string): { text: string; strippedLength: number } {
  const match = CODE_PREFIX_PATTERN.exec(raw)
  if (!match) return { text: raw, strippedLength: 0 }
  return { text: raw.slice(match[0].length), strippedLength: match[0].length }
}

function countAlphanumeric(text: string): number {
  let count = 0
  for (let i = 0; i < text.length; i++) {
    const ch = text.charCodeAt(i)
    const isDigit = ch >= 48 && ch <= 57
    const isUpper = ch >= 65 && ch <= 90
    const isLower = ch >= 97 && ch <= 122
    if (isDigit || isUpper || isLower) count += 1
  }
  return count
}

function caretFromAlphanumericIndex(formatted: string, alnumIndex: number, keepAfterHyphen = false): number {
  const clamped = Math.max(0, Math.min(alnumIndex, DEVICE_CODE_LENGTH))
  if (formatted.length <= DEVICE_CODE_SEGMENT_LENGTH) {
    return Math.min(clamped, formatted.length)
  }
  if (clamped < DEVICE_CODE_SEGMENT_LENGTH) return clamped
  if (clamped === DEVICE_CODE_SEGMENT_LENGTH) {
    return keepAfterHyphen ? DEVICE_CODE_SEGMENT_LENGTH + 1 : DEVICE_CODE_SEGMENT_LENGTH
  }
  return Math.min(clamped + 1, formatted.length)
}

/**
 * Normalizes a terminal device verification code for user entry and clipboard paste.
 * Strips an optional `Code:` prefix, uppercases ASCII letters, drops separators and
 * whitespace, caps at 10 alphanumeric characters, and inserts a hyphen after the
 * fifth character once the second segment begins.
 */
export function formatDeviceCode(raw: string): string {
  const { text } = stripCodePrefix(raw)
  const cleaned = text
    .toUpperCase()
    .replace(/[^A-Z0-9]/g, '')
    .slice(0, DEVICE_CODE_LENGTH)

  if (cleaned.length <= DEVICE_CODE_SEGMENT_LENGTH) return cleaned
  return `${cleaned.slice(0, DEVICE_CODE_SEGMENT_LENGTH)}-${cleaned.slice(DEVICE_CODE_SEGMENT_LENGTH)}`
}

/**
 * Applies a live edit to a formatted device code while preserving caret position and
 * distinguishing backward (`Backspace`) vs forward (`Delete`) deletion across the
 * auto-inserted hyphen.
 */
export function applyDeviceCodeEdit(
  previous: string,
  nextRaw: string,
  options: DeviceCodeEditOptions = {},
): DeviceCodeEditResult {
  const deletedOnlyHyphen =
    previous.length === nextRaw.length + 1 &&
    previous[DEVICE_CODE_SEGMENT_LENGTH] === '-' &&
    `${previous.slice(0, DEVICE_CODE_SEGMENT_LENGTH)}${previous.slice(DEVICE_CODE_SEGMENT_LENGTH + 1)}` === nextRaw

  if (deletedOnlyHyphen) {
    if (options.inputType === 'deleteContentBackward') {
      const value = formatDeviceCode(
        `${previous.slice(0, DEVICE_CODE_SEGMENT_LENGTH - 1)}${previous.slice(DEVICE_CODE_SEGMENT_LENGTH + 1)}`,
      )
      return { value, caret: DEVICE_CODE_SEGMENT_LENGTH - 1 }
    }
    if (options.inputType === 'deleteContentForward') {
      const value = formatDeviceCode(
        `${previous.slice(0, DEVICE_CODE_SEGMENT_LENGTH)}${previous.slice(DEVICE_CODE_SEGMENT_LENGTH + 2)}`,
      )
      return { value, caret: Math.min(DEVICE_CODE_SEGMENT_LENGTH, value.length) }
    }
    const value = formatDeviceCode(nextRaw)
    const caret =
      typeof options.selectionStart === 'number'
        ? caretFromAlphanumericIndex(value, countAlphanumeric(nextRaw.slice(0, options.selectionStart)))
        : value.length
    return { value, caret }
  }

  const value = formatDeviceCode(nextRaw)
  if (typeof options.selectionStart !== 'number') {
    return { value, caret: value.length }
  }

  const { text, strippedLength } = stripCodePrefix(nextRaw)
  const adjustedSelection = Math.max(0, Math.min(options.selectionStart - strippedLength, text.length))
  const alnumBeforeCaret = countAlphanumeric(text.slice(0, adjustedSelection))
  const keepAfterHyphen =
    adjustedSelection > 0 &&
    text[adjustedSelection - 1] === '-' &&
    alnumBeforeCaret === DEVICE_CODE_SEGMENT_LENGTH &&
    value.length > DEVICE_CODE_SEGMENT_LENGTH

  return { value, caret: caretFromAlphanumericIndex(value, alnumBeforeCaret, keepAfterHyphen) }
}

export function isDeviceAuthorizeSearch(searchParams: Pick<URLSearchParams, 'has'>): boolean {
  return searchParams.has('device') && !searchParams.has('response_type')
}

export function buildCliLoginHref(search: string): string {
  return search.startsWith('?') ? `/login?cli=${encodeURIComponent(search)}` : '/login'
}

export function classifyCliAuthorizeError(error: unknown, phase: CliAuthorizePhase): CliAuthorizeFailureKind {
  const candidate =
    error && typeof error === 'object' ? (error as { status?: unknown; code?: unknown; message?: unknown }) : null
  const status = typeof candidate?.status === 'number' ? candidate.status : undefined
  const code = typeof candidate?.code === 'string' ? candidate.code : undefined
  const message =
    error instanceof Error ? error.message : typeof candidate?.message === 'string' ? candidate.message : ''

  if (status === 401 || code === 'unauthorized') return 'unauthenticated'

  if (phase === 'verify' && status === 400) return 'invalid-code'

  if (phase === 'device-authorize' && status === 400) return 'expired'

  if (
    (phase === 'consent' || phase === 'authorize') &&
    status === 400 &&
    (code === 'invalid_grant' || message === 'invalid_grant')
  ) {
    return 'expired'
  }

  return 'failed'
}
