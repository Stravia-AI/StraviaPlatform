import { on } from 'svelte/events'

/** 行内控件自行处理操作，不触发行选择或主入口。 */
export function isInteractiveTarget(target: EventTarget | null): boolean {
  return (
    target instanceof Element &&
    Boolean(target.closest('a, button, input, select, textarea, [role="button"], [role="menuitem"]'))
  )
}

/** 桌面表格和紧凑列表共用名称上的链接或按钮，不为整行维护第二份目的地或 Tab 停靠点。 */
export function resourceRows(node: HTMLElement) {
  return on(node, 'click', (event) => {
    if (event.defaultPrevented || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return
    const target = event.target
    if (!(target instanceof Element) || isInteractiveTarget(target)) return
    const row = target.closest('[data-data-table-row-index], .route-mobile-row, [data-resource-row]')
    if (!row || window.getSelection()?.isCollapsed === false) return
    row.querySelector<HTMLElement>('[data-row-primary]')?.click()
  })
}
