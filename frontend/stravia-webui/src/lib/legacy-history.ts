/** 打开移动导航时，保留现有页面历史、新建浅路由或前进到已有抽屉条目。 */
export type DrawerHistory = 'local' | 'push' | 'forward'

// 浏览器窗口只挂载一个工作区壳层。仅在抽屉打开期间保留该窗口的返回处理器。
let drawer: { index: number; close: () => void } | undefined

/** 读取当前 Kit 3 历史条目序号；非 Kit 条目无序号，不接管其遍历。 */
export function historyIndex(): number | undefined {
  const state = history.state as { 'sveltekit:metadata'?: { historyIndex?: number } } | null
  return state?.['sveltekit:metadata']?.historyIndex
}

/** 监听普通移动抽屉的站内后退，直到调用方中止 signal；浅路由抽屉由 Kit 还原。 */
export function watchDrawerBack(close: () => void, signal: AbortSignal): void {
  const index = historyIndex()
  if (index === undefined) return
  drawer = { index, close }
  signal.addEventListener('abort', () => {
    drawer = undefined
  })
}

/** 客户端初始化时在 Kit 路由器前注册。前进时只收起抽屉，后退还需还原原条目，避免触发离开守卫。 */
export function handleDrawerBack(event: PopStateEvent): void {
  if (!drawer) return
  const target = historyIndex()
  if (target === undefined || target === drawer.index) return
  const { index, close } = drawer
  close()
  if (target > index) return
  // Window 自身就是 popstate 的事件目标，后注册的捕获监听器不能保证先于 Kit 执行。
  // Kit 仍停在原序号，回到该条目时会忽略这次还原，不会再次导航。
  event.stopImmediatePropagation()
  history.go(index - target)
}
