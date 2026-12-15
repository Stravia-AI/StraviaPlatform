<script lang="ts">
import { resolve } from '$app/paths'
import { formatNumber, formatPercent } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import ModelMark from './model-mark.svelte'

let {
  name,
  href,
  count,
  total,
  rank,
  modelId,
}: { name: string; href?: string; count: number; total?: number; rank: number; modelId?: string | null } = $props()
// 汇总和明细分别刷新；口径暂时不一致时只显示实际请求量。
const share = $derived(total && total >= count ? count / total : null)
</script>

<div class="flex min-w-0 items-center gap-2.5 py-2 tabular-nums">
  {#if modelId}
    <ModelMark {modelId} />
  {:else}
    <span class="font-technical w-5 shrink-0 text-center text-xs text-muted-foreground">{rank}</span>
  {/if}
  {#if href}
    <a class="min-w-0 flex-1 truncate hover:text-primary hover:underline" href={resolve(href)} title={name}>{name}</a>
  {:else}
    <span class="min-w-0 flex-1 truncate text-muted-foreground" title={name}>{name}</span>
  {/if}
  <span class="font-technical"><span class="sr-only">{m.common_total_requests()} </span>{formatNumber(count)}</span>
  {#if share != null}
    <span class="w-14 text-end font-technical text-xs text-muted-foreground">{formatPercent(share)}</span>
  {/if}
</div>
