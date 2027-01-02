<script lang="ts">
import { Button } from '#lib/components/ui/button/index.js'
import { formatNumber } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'

let {
  items,
  total,
  hasMore,
  active,
  loading,
  failed,
  onloadmore,
}: {
  items: readonly unknown[]
  total: number
  hasMore: boolean
  active: boolean
  loading: boolean
  failed: boolean
  onloadmore: () => void
} = $props()

let footer = $state<HTMLDivElement>()

$effect(() => {
  if (!active || !hasMore || loading || failed || !items.length || !footer?.parentElement) return
  // 摘要固定在滚动区外，不能拿它做哨兵。桌面表格和窄屏列表常驻，只观察当前可见布局的末行。
  const roots = footer.parentElement.querySelectorAll<HTMLElement>(
    '[data-slot="data-table-viewport"] [data-scroll-area-viewport], ul.mobile-list',
  )
  let observer: IntersectionObserver | undefined
  const resize = new ResizeObserver(() => {
    observer?.disconnect()
    const root = Array.from(roots).find((node) => node.clientHeight > 0)
    const last = root?.querySelector('tbody > tr:last-child, :scope > li:last-child')
    if (!root || !last) return
    observer = new IntersectionObserver(
      ([entry], current) => {
        if (current !== observer || !entry.isIntersecting || !root.clientHeight || document.hidden) return
        current.disconnect()
        observer = undefined
        onloadmore()
      },
      { root, rootMargin: '0px 0px 200px' },
    )
    observer.observe(last)
  })
  roots.forEach((root) => resize.observe(root))
  return () => {
    resize.disconnect()
    observer?.disconnect()
    observer = undefined
  }
})
</script>

{#if total > 0}
  <div
    bind:this={footer}
    class="flex shrink-0 flex-wrap items-center justify-center gap-2 border-t px-3 py-2 text-xs text-muted-foreground tabular-nums">
    <span role="status">
      {hasMore
        ? m.observation_showing_count({ loaded: formatNumber(items.length), total: formatNumber(total) })
        : m.observation_all_shown({ total: formatNumber(total) })}
      {#if hasMore && loading}<span class="ms-1">{m.observation_loading_more()}</span>{/if}
    </span>
    {#if hasMore && failed}
      <span role="alert">{m.observation_load_more_failed()}</span>
      <Button variant="ghost" size="sm" disabled={!active} onclick={onloadmore}>{m.common_retry()}</Button>
    {/if}
  </div>
{/if}
