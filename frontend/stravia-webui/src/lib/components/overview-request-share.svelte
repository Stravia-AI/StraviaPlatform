<script lang="ts">
import { resolve } from '$app/paths'
import { formatNumber, formatPercent } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { Progress } from './ui/progress/index.js'

let { name, href, count, total }: { name: string; href?: string; count: number; total?: number } = $props()
// 汇总和明细分别刷新；口径暂时不一致时只显示实际请求量。
const share = $derived(total && total >= count ? count / total : null)
</script>

<div
  class="grid min-w-0 grid-cols-[minmax(0,1fr)_auto_auto] items-center gap-x-3 gap-y-1.5 py-2.5 tabular-nums @min-[24rem]/overview:grid-cols-[minmax(0,1fr)_minmax(0,1.5fr)_minmax(4rem,auto)_4.25rem]">
  {#if href}
    <a class="truncate hover:text-primary hover:underline" href={resolve(href)} title={name}>{name}</a>
  {:else}
    <span class="truncate text-muted-foreground" title={name}>{name}</span>
  {/if}
  {#if share != null}
    <Progress
      class="col-span-full row-start-2 @min-[24rem]/overview:col-span-1 @min-[24rem]/overview:row-auto"
      value={share * 100}
      aria-hidden="true" />
  {/if}
  <span class="col-start-[-3] text-end">
    <span class="sr-only">{m.common_total_requests()} </span>{formatNumber(count)}
  </span>
  <span class="text-end text-muted-foreground">{formatPercent(share)}</span>
</div>
