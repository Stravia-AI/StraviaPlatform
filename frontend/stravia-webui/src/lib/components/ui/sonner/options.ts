import type { ExternalToast } from 'svelte-sonner'

/**
 * 含交互按钮或常驻/进度卡片的通知落在右下角并开启指针交互（支持点击与悬停暂停自动关闭）；
 * 纯瞬时反馈与报错保持默认 `top-center` 与 `pointer-events-none`。
 */
export const INTERACTIVE_TOAST_OPTIONS = {
  position: 'bottom-right',
  style: 'pointer-events: auto;',
} as const satisfies Pick<ExternalToast, 'position' | 'style'>
