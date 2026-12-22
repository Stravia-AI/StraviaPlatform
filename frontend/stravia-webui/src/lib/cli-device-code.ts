export const DEVICE_CODE_SEGMENT_LENGTH = 5
export const DEVICE_CODE_LENGTH = DEVICE_CODE_SEGMENT_LENGTH * 2

export type CliAuthorizePhase = 'consent' | 'verify' | 'device-authorize' | 'authorize'
export type CliAuthorizeFailureKind = 'invalid-code' | 'unauthenticated' | 'expired' | 'failed'

/**
 * Normalizes a terminal device verification code for user entry and clipboard paste.
 * Strips an optional `Code:` prefix, uppercases ASCII letters, drops separators and
 * whitespace, caps at 10 alphanumeric characters, and inserts a hyphen after the
 * fifth character once the second segment begins.
 */
export function formatDeviceCode(raw: string): string {
  const withoutPrefix = raw.replace(/^\s*code\s*[:：]\s*/i, '')
  const cleaned = withoutPrefix
    .toUpperCase()
    .replace(/[^A-Z0-9]/g, '')
    .slice(0, DEVICE_CODE_LENGTH)

  if (cleaned.length <= DEVICE_CODE_SEGMENT_LENGTH) return cleaned
  return `${cleaned.slice(0, DEVICE_CODE_SEGMENT_LENGTH)}-${cleaned.slice(DEVICE_CODE_SEGMENT_LENGTH)}`
}

/**
 * Applies a live edit to a formatted device code while letting Backspace remove
 * the character before the auto-inserted hyphen instead of getting stuck on `-`.
 */
export function applyDeviceCodeEdit(previous: string, nextRaw: string): string {
  const deletedOnlyHyphen =
    previous.length === nextRaw.length + 1 &&
    previous[DEVICE_CODE_SEGMENT_LENGTH] === '-' &&
    `${previous.slice(0, DEVICE_CODE_SEGMENT_LENGTH)}${previous.slice(DEVICE_CODE_SEGMENT_LENGTH + 1)}` === nextRaw

  if (deletedOnlyHyphen) {
    return formatDeviceCode(
      `${previous.slice(0, DEVICE_CODE_SEGMENT_LENGTH - 1)}${previous.slice(DEVICE_CODE_SEGMENT_LENGTH + 1)}`,
    )
  }

  return formatDeviceCode(nextRaw)
}

export function deviceCodeSegments(formatted: string): readonly [string, string] {
  const compact = formatDeviceCode(formatted).replace('-', '')
  return [compact.slice(0, DEVICE_CODE_SEGMENT_LENGTH), compact.slice(DEVICE_CODE_SEGMENT_LENGTH)] as const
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
