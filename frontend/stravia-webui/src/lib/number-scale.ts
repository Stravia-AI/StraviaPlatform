import { fromStore, writable } from 'svelte/store'

/** 用量计数的进位制，与界面语言和计费单位无关。 */
export type NumberScale = 'international' | 'chinese'

/** 未配置或无法识别的账号偏好统一使用国际制。 */
export function parseNumberScale(value: unknown): NumberScale {
  return value === 'chinese' ? value : 'international'
}

/** 普通 TS 格式化函数和 Svelte 视图共享的响应式首屏偏好。 */
export const numberScale = fromStore(writable<NumberScale>('international'))
