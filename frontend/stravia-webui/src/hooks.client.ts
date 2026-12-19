import type { ClientInit, HandleClientError } from '@sveltejs/kit/hooks'

import { handleDrawerBack } from '#lib/legacy-history.js'
import { classifyRouteError } from '#lib/route-error.js'

/** 在 Kit 启动路由器之前注册一次，监听器与浏览器文档同寿命。 */
export const init: ClientInit = () => {
  window.addEventListener('popstate', handleDrawerBack)
}

// 原始异常只进入浏览器控制台；页面只拿到经过分类的安全原因。
export const handleError: HandleClientError = ({ error }) => {
  console.error(error)
  return { reason: classifyRouteError(error) }
}
