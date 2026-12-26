// 仅检查 JSON 原值。生成的 Valibot int64 校验会接受数字字符串并转为 bigint，
// 而 SDK 消费方需要 number；对象是否允许额外字段也由各快照契约决定。
export type Check = (value: unknown) => boolean
export type Row = Record<string, unknown>

export function row(value: unknown): value is Row {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

export const text = (value: unknown) => typeof value === 'string'
export const flag = (value: unknown) => typeof value === 'boolean'

export function nullable(check: Check): Check {
  return (value) => value === null || check(value)
}

export function optional(check: Check): Check {
  return (value) => value === undefined || check(value)
}

export function arrayOf(check: Check): Check {
  return (value) => Array.isArray(value) && value.every(check)
}

export const nullableText = nullable(text)
export const nullableSafeInteger = nullable(Number.isSafeInteger)
