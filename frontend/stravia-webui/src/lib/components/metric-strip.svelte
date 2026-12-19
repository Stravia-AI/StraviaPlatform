<script lang="ts">
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import UsageCount from './usage-count.svelte'

export interface MetricItem {
  label: string
  /** 数值为可复制的用量计数；金额、时长等由调用方预先格式化。 */
  value: string | number | null | undefined
  detail?: string
  tone?: 'default' | 'error'
}

interface Props {
  metrics?: MetricItem[]
  label?: string
  loading?: boolean
  loadingLabel?: string
  placeholderCount?: number
}

let { metrics = [], label, loading = false, loadingLabel, placeholderCount = 6 }: Props = $props()
</script>

<div class="route-metric-strip" aria-label={loading ? loadingLabel : label} aria-busy={loading}>
  {#if loading}
    {#each Array(placeholderCount) as _, index (index)}
      <div class="route-metric-strip__item">
        <Skeleton class="h-5 w-24 max-w-full" /><Skeleton class="mt-1 h-6 w-20 max-w-full" />
      </div>
    {/each}
  {:else}
    {#each metrics as metric (metric.label)}
      <div class="route-metric-strip__item">
        <p class="text-sm leading-5 font-medium text-muted-foreground">{metric.label}</p>
        <p
          class={[
            'font-technical mt-1 text-lg leading-6 font-medium tabular-nums',
            metric.tone === 'error' && 'text-destructive',
          ]}>
          {#if typeof metric.value === 'string'}
            {metric.value}
          {:else}
            <UsageCount value={metric.value} />
          {/if}
        </p>
        {#if metric.detail}<p class="mt-1 text-xs text-muted-foreground">{metric.detail}</p>{/if}
      </div>
    {/each}
  {/if}
</div>

<style>
@layer components {
  .route-metric-strip {
    display: grid;
    min-width: 0;
    padding: 1rem clamp(0.875rem, 1.5cqi, 1.5rem);
    background: color-mix(in oklch, var(--primary) 4%, var(--card));
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 10rem), 1fr));
    gap: 1rem;
  }

  .route-metric-strip__item {
    min-width: 0;
    overflow-wrap: anywhere;
  }

  @container route-page (width < 36rem) {
    .route-metric-strip {
      grid-template-columns: repeat(2, minmax(0, 1fr));
    }
  }
}
</style>
