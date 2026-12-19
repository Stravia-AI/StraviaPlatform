<script lang="ts">
import { resolve } from '$app/paths'
import { formatPercent } from '#lib/format.js'
import UsageCount from './usage-count.svelte'
import * as m from '#lib/paraglide/messages.js'
import { Progress } from './ui/progress/index.js'
import * as Item from './ui/item/index.js'

let { name, href, count, total }: { name: string; href?: string; count: number; total?: number } = $props()
// 汇总和明细分别刷新；口径暂时不一致时只显示实际请求量。
const share = $derived(total && total >= count ? count / total : null)
const id = $props.id()
</script>

<Item.Root
  class={[
    href && 'relative hover:bg-muted',
    'grid grid-cols-[minmax(0,1fr)_auto_auto] gap-x-3 gap-y-1.5 border-0 px-0 tabular-nums @min-[24rem]/overview:grid-cols-[minmax(0,1fr)_minmax(0,1.5fr)_minmax(4rem,auto)_4.25rem]',
  ]}>
  {#if href}
    <a
      href={resolve(href)}
      aria-describedby="{id}-count {id}-share"
      class="min-w-0 wrap-anywhere before:absolute before:inset-0">
      {name}
    </a>
  {:else}
    <span class="min-w-0 wrap-anywhere text-muted-foreground">{name}</span>
  {/if}
  {#if share != null}
    <Progress
      class="pointer-events-none col-span-full row-start-2 @min-[24rem]/overview:col-span-1 @min-[24rem]/overview:row-auto"
      value={share * 100}
      aria-hidden="true" />
  {/if}
  <span id="{id}-count" class="col-start-[-3] text-end [&_button]:relative">
    <span class="sr-only">{m.common_total_requests()} </span><UsageCount value={count} />
  </span>
  <span id="{id}-share" class="text-end text-muted-foreground">{formatPercent(share)}</span>
</Item.Root>
