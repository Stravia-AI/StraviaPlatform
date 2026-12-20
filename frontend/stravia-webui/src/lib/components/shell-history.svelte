<script lang="ts">
import { afterNavigate, snapshot } from '$app/navigation'
import { page } from '$app/state'
import { onMount, type Snippet } from 'svelte'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import ArrowRightIcon from '@lucide/svelte/icons/arrow-right'
import { Button } from '#lib/components/ui/button/index.js'
import { Separator } from '#lib/components/ui/separator/index.js'
import { isMacOsPlatform } from '#lib/desktop-worker.js'
import { historyIndex, type DrawerHistory } from '#lib/legacy-history.js'
import * as m from '#lib/paraglide/messages.js'

let {
  mobile,
  menu,
  title,
  children,
}: { mobile: boolean; menu: Snippet<[DrawerHistory]>; title: Snippet; children: Snippet<[boolean, () => void]> } =
  $props()
const mac = isMacOsPlatform()
let back = $state(false)
let next = $state<'page' | 'drawer' | 'unknown' | null>(null)
const forward = $derived(next === 'page')
const drawerHistory = $derived<DrawerHistory>(next === 'drawer' ? 'forward' : back || next ? 'local' : 'push')

const navigation = window.navigation
if (navigation?.currentEntry) {
  let drawerKey: string | undefined
  afterNavigate(() => {
    if (page.state.navigationDrawer) drawerKey = navigation.currentEntry?.key
  })
  function sync() {
    const index = navigation.currentEntry!.index
    const entries = navigation.entries()
    back = !!entries[index - 1]?.sameDocument
    const entry = entries[index + 1]
    // 抽屉与原页面同地址，按条目标识区分；跨文档的前进路径只保留，不作为工作区页面。
    if (!entry) next = null
    else if (entry.key === drawerKey) next = entry.url === location.href ? 'drawer' : null
    else next = entry.sameDocument ? 'page' : 'unknown'
  }
  onMount(() => {
    sync()
    navigation.addEventListener('currententrychange', sync)
    return () => navigation.removeEventListener('currententrychange', sync)
  })
} else {
  // 旧 WebView 只能读取当前 Kit 条目序号。刷新后若无法恢复范围，优先保留可能存在的前进路径。
  let first = historyIndex()
  let last = first
  let previous = first
  const visit = performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming | undefined
  if (visit?.type === 'reload' && history.length > 1) next = 'unknown'

  snapshot<{ first?: number; last?: number }>({
    id: 'shell-history',
    capture: () => ({ first, last }),
    restore: (range) => {
      // 只在重挂载时恢复；普通遍历必须沿用当前分支，不能从旧快照复活已截断的前进页。
      if (first !== last || previous === undefined || range.first === undefined || range.last === undefined) return
      first = range.first
      last = range.last
      back = previous > first
      next = previous < last ? 'page' : null
    },
  })
  afterNavigate(({ type }) => {
    if (type === 'enter' || page.state.navigationDrawer) return
    const index = historyIndex()
    if (index === undefined) return
    first = Math.min(first ?? index, index)
    if (last === undefined || index > last || (type !== 'popstate' && index !== previous)) last = index
    previous = index
    back = index > first
    next = index < last ? 'page' : null
  })
}

function move(delta: -1 | 1) {
  // 所有入口都走原生遍历；由 Kit 统一处理草稿拦截、取消回滚和确认重放。
  if (delta < 0 ? back : forward) history.go(delta)
}

function keydown(event: KeyboardEvent) {
  if (event.defaultPrevented || event.isComposing || event.ctrlKey || event.shiftKey) return
  const alt = event.altKey && !event.metaKey
  const command = mac && event.metaKey && !event.altKey
  const left = (alt && event.key === 'ArrowLeft') || (command && event.key === '[')
  const right = (alt && event.key === 'ArrowRight') || (command && event.key === ']')
  if (!left && !right) return
  event.preventDefault()
  if (!event.repeat) move(left ? -1 : 1)
}

function sideButton(event: MouseEvent) {
  if (event.defaultPrevented || (event.button !== 3 && event.button !== 4)) return
  // 浏览器与桌面 WebView 的默认处理时机不同；两端都阻止默认行为，只在抬起时遍历一次。
  event.preventDefault()
  if (event.type === 'mouseup') move(event.button === 3 ? -1 : 1)
}
</script>

<svelte:window onkeydown={keydown} onmousedown={sideButton} onmouseup={sideButton} />

{#snippet controls()}
  <div class="flex shrink-0 items-center text-muted-foreground" data-no-drag>
    <span title={`${m.app_shell_history_back()} (${mac ? '⌘[' : 'Alt+←'})`}>
      <Button
        variant="ghost"
        size="icon"
        class="size-(--shell-target)"
        aria-label={m.app_shell_history_back()}
        aria-keyshortcuts={mac ? 'Meta+[ Alt+ArrowLeft' : 'Alt+ArrowLeft'}
        disabled={!back}
        onclick={() => move(-1)}>
        <ArrowLeftIcon />
      </Button>
    </span>
    {#if !mobile}
      <span title={`${m.app_shell_history_forward()} (${mac ? '⌘]' : 'Alt+→'})`}>
        <Button
          variant="ghost"
          size="icon"
          class="size-(--shell-target)"
          aria-label={m.app_shell_history_forward()}
          aria-keyshortcuts={mac ? 'Meta+] Alt+ArrowRight' : 'Alt+ArrowRight'}
          disabled={!forward}
          onclick={() => move(1)}>
          <ArrowRightIcon />
        </Button>
      </span>
    {/if}
  </div>
  {#if !mobile}
    <Separator orientation="vertical" class="ms-2 me-3 data-[orientation=vertical]:h-4" />
  {/if}
{/snippet}

<!-- 跨断点只移动历史按钮，保留标题内项目切换器的打开状态和搜索内容。 -->
{#if mobile}{@render menu(drawerHistory)}{:else}{@render controls()}{/if}
{@render title()}
{#if mobile}{@render controls()}{/if}
{@render children(forward, () => move(1))}
