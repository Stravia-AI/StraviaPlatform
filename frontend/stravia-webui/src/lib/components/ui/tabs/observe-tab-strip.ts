// 路由链接和页内页签共用同一滚动策略，只调整横向位置，不联动页面或弹层。
export function observeTabStrip(list: HTMLElement) {
  if (list.dataset.orientation === 'vertical') return

  function reveal(item: Element | null) {
    if (!item || list.scrollWidth <= list.clientWidth) return
    const box = item.getBoundingClientRect()
    const viewport = list.getBoundingClientRect()
    if (box.left < viewport.left) list.scrollLeft += box.left - viewport.left
    else if (box.right > viewport.right) list.scrollLeft += box.right - viewport.right
  }

  function revealCurrent() {
    reveal(list.querySelector(':scope > :is([aria-current="page"], [aria-selected="true"])'))
  }

  function onFocus(event: FocusEvent) {
    if (event.target instanceof Element) reveal(event.target)
  }

  // 计数徽章、字体、可用页签和容器宽度都可能异步变化。
  const sizes = new ResizeObserver(revealCurrent)
  function observeSizes() {
    sizes.disconnect()
    sizes.observe(list)
    for (const item of list.children) sizes.observe(item)
  }
  observeSizes()
  const changes = new MutationObserver((records) => {
    if (records.some((record) => record.target === list)) observeSizes()
    if (records.some((record) => record.type === 'attributes')) revealCurrent()
  })
  changes.observe(list, { childList: true, subtree: true, attributeFilter: ['aria-current', 'aria-selected'] })
  list.addEventListener('focusin', onFocus)
  return () => {
    sizes.disconnect()
    changes.disconnect()
    list.removeEventListener('focusin', onFocus)
  }
}
