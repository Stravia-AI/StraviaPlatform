<script lang="ts">
import { formatAmount } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { resetTime } from '#lib/spend.js'
import type { Project } from '#lib/types.js'

let {
  source,
  symbol,
  projectBudget = false,
}: {
  projectBudget?: boolean
  source: Pick<Project, 'spend_limit' | 'spend_reset_policy' | 'spend'>
  symbol?: string
} = $props()
const policy = $derived(source.spend_reset_policy)
const next = $derived(source.spend?.next_reset_at)
</script>

{#if source.spend_limit != null}
  <span class="block text-xs whitespace-normal text-muted-foreground wrap-anywhere tabular-nums">
    {#if symbol}{projectBudget ? m.projects_spend_limit() : m.spend_limit()}: {formatAmount(source.spend_limit, symbol)} ·
    {/if}
    {#if policy}
      {policy.type === 'monthly'
        ? m.spend_monthly_on({ day: policy.day })
        : policy.days === 1
          ? m.spend_daily()
          : m.spend_every_days({ days: policy.days })}
      · {policy.time}
      {policy.timezone}
      <span class="block">{m.spend_next_reset()}: {next ? resetTime(next, policy.timezone) : '—'}</span>
    {:else}
      {m.spend_fixed()}
    {/if}
  </span>
{/if}
