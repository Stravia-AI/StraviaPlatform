<script lang="ts">
import { resolve } from '$app/paths'
import { formatNumber, formatPercent } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { Progress } from './ui/progress/index.js'
import * as Item from './ui/item/index.js'

let { name, href, count, total }: { name: string; href?: string; count: number; total?: number } = $props()
// 汇总和明细分别刷新；口径暂时不一致时只显示实际请求量。
const share = $derived(total && total >= count ? count / total : null)
const id = $props.id()
</script>

{#snippet reading()}
  <span class="min-w-0 wrap-anywhere" class:text-muted-foreground={!href}>{name}</span>
  {#if share != null}
    <Progress
      class="col-span-full row-start-2 @min-[24rem]/overview:col-span-1 @min-[24rem]/overview:row-auto"
      value={share * 100}
      aria-hidden="true" />
  {/if}
  <span id="{id}-count" class="col-start-[-3] text-end">
    <span class="sr-only">{m.common_total_requests()} </span>{formatNumber(count)}
  </span>
  <span id="{id}-share" class="text-end text-muted-foreground">{formatPercent(share)}</span>
{/snippet}

<Item.Root
  class="grid grid-cols-[minmax(0,1fr)_auto_auto] gap-x-3 gap-y-1.5 border-0 px-0 tabular-nums @min-[24rem]/overview:grid-cols-[minmax(0,1fr)_minmax(0,1.5fr)_minmax(4rem,auto)_4.25rem]">
  {#snippet child({ props })}
    {#if href}
      <a {...props} href={resolve(href)} aria-label={name} aria-describedby="{id}-count {id}-share">
        {@render reading()}
      </a>
    {:else}
      <div {...props}>{@render reading()}</div>
    {/if}
  {/snippet}
</Item.Root>
