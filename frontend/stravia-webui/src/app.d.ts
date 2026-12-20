import type { RouteErrorReason } from '#lib/route-error.js'
import type { WindowMaterial } from '#lib/window-chrome.js'

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown
    __STRAVIA_WINDOW_MATERIAL__?: WindowMaterial
  }

  namespace App {
    interface PageState {
      projectReturn?: string
      /** 旧浏览器直达工作区时，用同地址的浅路由承接抽屉返回。 */
      navigationDrawer?: boolean
      createdProvider?: string
    }

    interface Error {
      message: string
      /** 经分类的安全失败原因；缺省时错误页只显示通用恢复说明。 */
      reason?: RouteErrorReason
    }
  }
}

export {}
