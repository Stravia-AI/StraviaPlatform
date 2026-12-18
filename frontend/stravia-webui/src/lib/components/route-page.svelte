<script lang="ts">
import type { HTMLAttributes } from 'svelte/elements'
import { resourceRows } from './ui/data-table/row-interaction.js'
import './route-page.css'
import './route-table.css'

/** 页面只选择内容布局；Shell 负责边距、可用高度和页面滚动。独立页自行提供 main 地标。 */
interface Props extends HTMLAttributes<HTMLElement> {
  variant?: 'workspace' | 'settings' | 'table' | 'canvas' | 'split' | 'reading' | 'standalone'
  /** Constrain the whole list, including its header. Independent of the scrolling variant. */
  resource?: 'entry' | 'list' | 'comparison'
  empty?: boolean
  ref?: HTMLElement | null
}

let {
  variant = 'workspace',
  resource,
  empty = false,
  ref = $bindable(null),
  class: className,
  children,
  ...rest
}: Props = $props()
</script>

<svelte:element
  this={variant === 'standalone' ? 'main' : 'div'}
  bind:this={ref}
  {@attach resource ? resourceRows : undefined}
  data-variant={variant}
  data-resource={resource}
  class={[
    variant === 'standalone'
      ? 'flex min-h-full min-w-0 flex-col bg-background p-(--page-inset) sm:p-[calc(2*var(--page-inset))] [&>:only-child]:m-auto'
      : 'route-page',
    empty && 'route-page-empty',
    className,
  ]}
  {...rest}>
  {@render children?.()}
</svelte:element>
