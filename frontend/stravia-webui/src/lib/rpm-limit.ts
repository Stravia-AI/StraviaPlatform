export const maxRpmLimit = 2_147_483_647

export function validRpmLimit(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value > 0 && value <= maxRpmLimit
}

/** 浏览器会把 badInput 的 value 也置空，用 null 保留非法输入；只有空串表示清除。 */
export function parseRpmLimit(input: string | null): number | null | undefined {
  if (input === '') return null
  const value = Number(input)
  return validRpmLimit(value) ? value : undefined
}
