<script lang="ts">
import Metrics from '@dawnroof/ui/components/metric-strip'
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
  report?: boolean
  metrics?: MetricItem[]
  label?: string
  loading?: boolean
  loadingLabel?: string
  placeholderCount?: number
}

let { report = false, metrics = [], label, loading = false, loadingLabel, placeholderCount = 6 }: Props = $props()
</script>

{#if !report}
  <Metrics items={metrics} ariaLabel={(loading ? loadingLabel : label) ?? ''} {loading} {placeholderCount}>
    {#snippet renderValue(metric: Pick<MetricItem, 'value'>)}
      {#if typeof metric.value === 'string'}{metric.value}{:else}<UsageCount value={metric.value} />{/if}
    {/snippet}
  </Metrics>
{:else}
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
{/if}
