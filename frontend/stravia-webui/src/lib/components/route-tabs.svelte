<script lang="ts" generics="T extends { id: string; label: () => string }">
import type { Snippet } from 'svelte'
import { resolve } from '$app/paths'
import Tabs from '@dawnroof/ui/components/route-tabs'
import { observeTabStrip } from './ui/tabs/observe-tab-strip.js'

/** 跨路由导航使用原生链接，页内面板切换仍使用 Tabs。 */
interface Props {
  label: string
  items: readonly T[]
  current: T['id']
  /** 返回交给 SvelteKit resolve 的站内路径。 */
  href: (id: T['id']) => string
  variant?: 'inline' | 'sticky'
  keepFocus?: boolean
  /** 吸顶栏实际高度，供锚点和键盘聚焦避让。 */
  height?: number
  suffix?: Snippet<[T]>
  actions?: Snippet
}

let {
  label,
  items,
  current,
  href,
  variant = 'inline',
  keepFocus,
  height = $bindable(0),
  suffix,
  actions,
}: Props = $props()

// 超宽屏限宽、壁纸偏移和安全区会改变两侧留白，按实际滚动视口延伸背景。
function measureStickyBar(bar: HTMLElement) {
  const main = bar.closest<HTMLElement>('.shell-main')
  const observer = new ResizeObserver(() => {
    height = bar.offsetHeight
    if (!main) return
    const left = main.getBoundingClientRect().left + main.clientLeft - main.scrollLeft
    const bounds = bar.getBoundingClientRect()
    bar.style.setProperty('--tabs-left', `${left - bounds.left}px`)
    bar.style.setProperty('--tabs-right', `${bounds.right - left - main.clientWidth}px`)
  })
  observer.observe(bar, { box: 'border-box' })
  if (main) observer.observe(main)
  return () => observer.disconnect()
}
</script>

{#snippet navigation()}
  <nav
    {@attach observeTabStrip}
    class="route-tabs"
    class:grow={variant === 'sticky'}
    data-variant="line"
    data-orientation="horizontal"
    aria-label={label}>
    {#each items as item (item.id)}
      <a
        data-active={current === item.id ? '' : undefined}
        aria-current={current === item.id ? 'page' : undefined}
        data-sveltekit-reset={keepFocus ? false : undefined}
        href={resolve(href(item.id))}>
        {item.label()}
        {@render suffix?.(item)}
      </a>
    {/each}
  </nav>
  {@render actions?.()}
{/snippet}

{#if variant === 'sticky'}
  <div class="route-tab-bar sticky-tabs" {@attach measureStickyBar}>
    {@render navigation()}
  </div>
{:else}
  {#if !actions && !suffix && !keepFocus}
    <Tabs
      ariaLabel={label}
      {current}
      items={items.map((item) => ({ id: item.id, label: item.label(), href: resolve(href(item.id)) }))} />
  {:else}
    <div class="route-tab-bar">
      {@render navigation()}
    </div>
  {/if}
{/if}

<style>
/* 上边距随正文滚走，避免滚动视口的 padding 把吸顶位置向下推。 */
:global(.shell-main):has(.sticky-tabs) {
  padding-top: 0;
}

:global(.shell-content):has(.sticky-tabs) {
  padding-top: var(--page-inset);
}

@container route-page (width >= 18rem) {
  .sticky-tabs {
    position: sticky;
    top: 0;
    z-index: 1;
    container-type: scroll-state;
  }

  /* 只延伸背景和分隔线，链接仍与页标题对齐。 */
  .sticky-tabs::before {
    content: '';
    position: absolute;
    inset: 0 var(--tabs-right, 0px) -1px var(--tabs-left, 0px);
    z-index: -1;
    pointer-events: none;
    border-bottom: inherit;
    background: color-mix(in oklab, var(--background) 75%, transparent);
    backdrop-filter: blur(12px);
  }
}

@container scroll-state(stuck: none) {
  .sticky-tabs::before {
    content: none;
  }
}
</style>
