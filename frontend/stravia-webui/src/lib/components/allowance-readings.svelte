<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { localeState } from '#lib/localization.svelte.js'
import {
  allowanceLabel,
  allowanceTime,
  allowanceWindowAlert,
  formatAllowanceAmount,
  formatAllowancePercent,
  usedPercent,
} from '#lib/provider-allowance-format.js'
import {
  projectedRemainingPercent,
  remainingPercent,
  type AllowanceSummary,
  type AllowanceWindow,
} from '#lib/provider-allowance-summary.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { cn } from '#lib/utils.js'

let {
  summary,
  fetchedAt,
  detail = false,
  compact = false,
  guarded = false,
}: { summary: AllowanceSummary; fetchedAt?: string; detail?: boolean; compact?: boolean; guarded?: boolean } = $props()
const locale = $derived(localeState.current)
const historical = $derived(summary.state === 'stale')
const groups = $derived.by(() => {
  if (!detail) return [summary.windows.slice(0, 1)]
  const account: AllowanceWindow[] = []
  const model: AllowanceWindow[] = []
  for (const window of summary.windows) (window.model ? model : account).push(window)
  return [account, model]
})
</script>

{#each groups as readings, index (index)}
  {#if readings.length}
    {#if detail && !historical}<h3 class="text-sm text-muted-foreground">
        {index ? m.allowances_model_allowances() : m.allowances_account()}
      </h3>{/if}
    <div class={cn('flex min-w-0 flex-col divide-y wrap-anywhere tabular-nums', detail && 'border-t')}>
      {#each readings as window (JSON.stringify([window.model, window.item.key]))}
        {@const { item, model, risk } = window}
        {@const percent = item.kind === 'balance' ? undefined : remainingPercent(item)}
        {@const value = item.remaining
          ? formatAllowanceAmount(item.remaining, locale)
          : formatAllowancePercent(percent, locale)}
        {@const label = (model ? model + ' · ' : '') + allowanceLabel(item)}
        {#if historical}
          <div class={cn('text-xs text-muted-foreground', detail && 'py-3')}>
            {#if model || item.kind !== 'balance'}{label} ·
            {/if}{m.allowances_previous({ value })}{#if fetchedAt}
              ({allowanceTime(fetchedAt)}){/if}
          </div>
        {:else}
          {@const alert = detail && allowanceWindowAlert(window)}
          <div
            class={cn(
              'flex flex-col text-xs gap-1 not-first:pt-2 not-last:pb-2',
              detail && 'gap-2 py-4 not-first:pt-4 not-last:pb-5',
              compact && 'gap-0.5',
            )}>
            <div
              class={cn(
                'flex items-baseline justify-between gap-2 text-sm',
                detail && 'font-medium',
                compact && 'text-xs text-muted-foreground',
              )}>
              <span class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                <span>{label}</span>
                {#if alert}
                  <span class={cn('text-xs font-medium', alert.tone === 'error' ? 'text-destructive' : 'text-warning')}>
                    {alert.label}
                  </span>
                {/if}
              </span>
              <span
                class={cn(
                  'shrink-0 text-sm font-semibold text-foreground',
                  detail && 'text-base',
                  risk === 3 ? 'text-destructive' : risk > 0 && 'text-warning',
                )}>
                {#if item.remaining || percent != null}
                  {item.kind === 'balance' ? value : m.allowances_remaining() + ' ' + value}
                {:else if item.used}{m.allowances_used()} {formatAllowanceAmount(item.used, locale)}
                {:else if item.limit}{m.allowances_limit()} {formatAllowanceAmount(item.limit, locale)}
                {:else}{m.allowances_condition_unknown()}{/if}
              </span>
            </div>
            {#if percent != null}
              <Progress
                value={Math.min(percent, 100)}
                aria-label={label + ' ' + m.allowances_remaining()}
                class={cn(
                  'h-1 bg-input',
                  detail && 'h-1.5',
                  risk === 3
                    ? '[&_[data-slot=progress-indicator]]:bg-destructive'
                    : risk > 0 && '[&_[data-slot=progress-indicator]]:bg-warning',
                )} />
            {/if}
            {#if item.reset_at != null || detail}
              <div class="flex flex-wrap items-center gap-x-4 gap-y-1 text-muted-foreground">
                {#if detail}
                  {@const projected = projectedRemainingPercent(item)}
                  {#if item.used}<span>
                      {m.allowances_used()}
                      {formatAllowanceAmount(item.used, locale, item.limit)}
                    </span>
                  {:else if percent != null}<span>
                      {m.allowances_used()}
                      {formatAllowancePercent(usedPercent(item), locale)}
                    </span>{/if}
                  {#if !item.used && item.limit}<span>
                      {m.allowances_limit()}
                      {formatAllowanceAmount(item.limit, locale)}
                    </span>{/if}
                  {#if risk === 2 && item.forecast.exhausts_at != null}
                    <span class="text-warning">
                      {m.allowances_depleted_by({ time: allowanceTime(item.forecast.exhausts_at) })}
                    </span>
                  {:else if projected != null}<span>
                      {m.allowances_projected({ value: formatAllowancePercent(projected, locale) })}
                    </span>{/if}
                  {#if !model && guarded}<span>
                      {item.guarded ? m.allowances_guard_enabled() : m.allowances_guard_off()}
                    </span>{/if}
                {/if}
                {#if item.reset_at != null}<span class={detail ? '@xl:ms-auto' : undefined}>
                    {m.allowances_reset_at({ time: allowanceTime(item.reset_at) })}
                  </span>{/if}
              </div>
            {/if}
          </div>
        {/if}
      {/each}
    </div>
  {/if}
{/each}
