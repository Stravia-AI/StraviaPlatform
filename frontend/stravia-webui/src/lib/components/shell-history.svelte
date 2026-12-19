<script lang="ts">
import { afterNavigate } from '$app/navigation'
import { onMount, type Snippet } from 'svelte'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import ArrowRightIcon from '@lucide/svelte/icons/arrow-right'
import { Button } from '#lib/components/ui/button/index.js'
import { Separator } from '#lib/components/ui/separator/index.js'
import { isMacOsPlatform } from '#lib/desktop-worker.js'
import * as m from '#lib/paraglide/messages.js'

let { mobile, children }: { mobile: boolean; children: Snippet<[boolean, () => void]> } = $props()
const mac = isMacOsPlatform()
let back = $state(false)
let forward = $state(false)

onMount(() => {
  const navigation = window.navigation
  if (!navigation?.currentEntry) return
  // 只看与应用共享文档的相邻条目，不把前一个网站或登录页当作工作区历史。
  function sync() {
    const index = navigation.currentEntry!.index
    const entries = navigation.entries()
    back = !!entries[index - 1]?.sameDocument
    forward = !!entries[index + 1]?.sameDocument
  }
  sync()
  navigation.addEventListener('currententrychange', sync)
  return () => navigation.removeEventListener('currententrychange', sync)
})

// 旧 WebView 没有 Navigation API。只读 Kit 3 的条目序号，按已完成的导航限定本次挂载的范围。
function legacyIndex() {
  if (window.navigation?.currentEntry) return
  const state = history.state as { 'sveltekit:metadata'?: { historyIndex?: number } } | null
  return state?.['sveltekit:metadata']?.historyIndex
}

// 启动和鉴权完成后壳层才会挂载，此时首次 enter 可能已结束。
let first = legacyIndex()
let last = first
let previous = first
afterNavigate(({ type }) => {
  const index = legacyIndex()
  if (typeof index !== 'number') return
  first = Math.min(first ?? index, index)
  if (last === undefined || index > last || (type !== 'popstate' && index !== previous)) last = index
  previous = index
  back = index > first
  forward = index < last
})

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
{@render children(forward, () => move(1))}
