<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { localeState } from '#lib/localization.svelte.js'
import { allowanceNow } from '#lib/allowance-clock.js'
import AllowanceReset from '#lib/components/allowance-reset.svelte'
import {
  allowanceDisplayKind,
  allowanceLabel,
  allowanceReading,
  allowanceResetText,
  allowanceStatus,
  allowanceTime,
  allowanceWindowAlert,
  compactAllowanceParts,
  formatAllowanceAmount,
  formatAllowancePercent,
  usedPercent,
} from '#lib/provider-allowance-format.js'
import {
  allowanceSpecialState,
  projectedRemainingPercent,
  type AllowanceSummary,
  type AllowanceWindow,
} from '#lib/provider-allowance-summary.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { cn } from '#lib/utils.js'

let {
  summary,
  fetchedAt,
  detail = false,
  guarded = false,
}: { summary: AllowanceSummary; fetchedAt?: string; detail?: boolean; guarded?: boolean } = $props()
const locale = $derived(localeState.current)
const historical = $derived(summary.state === 'stale')
const groups = $derived.by(() => {
  const account: AllowanceWindow[] = []
  const model: AllowanceWindow[] = []
  for (const window of summary.windows) (window.model ? model : account).push(window)
  return [account, model]
})
</script>

{#snippet preview(window: AllowanceWindow)}
  {@const { item, model } = window}
  {@const { label, period } = compactAllowanceParts(item)}
  {@const { value, percent } = allowanceReading(item, 'remaining', locale)}
  {@const status = allowanceStatus(summary)}
  {@const name = model ?? label}
  {@const fullName = (model ? model + ' · ' : '') + (period ? allowanceLabel(item) : label)}
  {@const meter = !historical && percent != null && !(allowanceDisplayKind(item) === 'measured' && item.remaining)}
  <div class="grid min-w-0 gap-1 text-xs text-muted-foreground tabular-nums wrap-anywhere">
    <div
      class={cn(
        'grid min-w-0 items-center gap-2',
        meter ? 'grid-cols-[min(38%,7rem)_minmax(0,1fr)_4rem]' : 'grid-cols-[minmax(min(32%,6rem),1fr)_auto]',
      )}>
      <span class="truncate" title={fullName}>{name}</span>
      {#if meter && percent != null}
        <Progress
          value={Math.min(percent, 100)}
          aria-label={fullName + ' ' + m.allowances_remaining()}
          class={cn(
            'h-1 bg-input',
            status.tone === 'error'
              ? '[&_[data-slot=progress-indicator]]:bg-destructive'
              : status.tone === 'warning' && '[&_[data-slot=progress-indicator]]:bg-warning',
          )} />
      {/if}
      <span
        class={cn(
          'min-w-0 text-end text-sm font-semibold',
          !historical && 'text-foreground',
          status.tone === 'error' ? 'text-destructive' : status.tone === 'warning' && 'text-warning',
        )}>
        {historical ? m.allowances_previous({ value }) : value}
      </span>
    </div>
    <div class="flex min-w-0 flex-wrap items-center gap-x-2 empty:hidden">
      {#if model}<span>{label}</span>{/if}
      {#if period}<span>{period}</span>{/if}
      {#if historical}
        <span>{status.label}</span>
        {#if fetchedAt}<span>{m.allowances_last_updated({ time: allowanceTime(fetchedAt) })}</span>{/if}
      {:else}
        <!-- 模型耗尽不能被误读成账户耗尽；只省略与账户 0% 重复的提示。 -->
        {@const exhaustedAccount = !model && window.risk === 3 && percent === 0 && meter}
        {#if summary.state !== 'normal' && !exhaustedAccount}<StatusIndicator compact {...status} />{/if}
        {#if item.reset_at != null}<span>{allowanceResetText(item.reset_at, allowanceNow())}</span>{/if}
      {/if}
    </div>
  </div>
{/snippet}

{#if !detail}
  {#if summary.windows[0]}
    {@render preview(summary.windows[0])}
  {:else}
    <StatusIndicator compact {...allowanceStatus(summary)} />
  {/if}
{:else}
  {#each groups as readings, index (index)}
    {#if readings.length}
      {#if !historical}<h3 class="text-sm text-muted-foreground">
          {index ? m.allowances_model_allowances() : m.allowances_account()}
        </h3>{/if}
      <div class="flex min-w-0 flex-col divide-y border-t wrap-anywhere tabular-nums">
        {#each readings as window (window.item)}
          {@const { item, model, risk } = window}
          {@const kind = allowanceDisplayKind(item)}
          {@const special = allowanceSpecialState(item)}
          {@const { percent, value } = allowanceReading(item, 'remaining', locale)}
          {@const label = (model ? model + ' · ' : '') + allowanceLabel(item)}
          {#if historical}
            <div class="py-3 text-xs text-muted-foreground">
              {#if model || kind !== 'balance'}{label} ·
              {/if}{m.allowances_previous({ value })}{#if fetchedAt}
                ({allowanceTime(fetchedAt)}){/if}
            </div>
          {:else}
            {@const alert = allowanceWindowAlert(window)}
            <div class="flex flex-col gap-2 py-4 text-xs not-last:pb-5">
              <div class="flex items-baseline justify-between gap-2 text-sm font-medium">
                <span class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                  <span>{label}</span>
                  {#if alert}
                    <span
                      class={cn('text-xs font-medium', alert.tone === 'error' ? 'text-destructive' : 'text-warning')}>
                      {alert.label}
                    </span>
                  {/if}
                </span>
                <span
                  class={cn(
                    'min-w-0 text-end text-base font-semibold text-foreground',
                    special === 'disabled'
                      ? 'text-muted-foreground'
                      : risk === 3
                        ? 'text-destructive'
                        : risk > 0 && 'text-warning',
                  )}>
                  {#if kind === 'balance' || kind === 'unlimited'}{value}
                  {:else if item.remaining || percent != null}
                    {m.allowances_remaining()}
                    {kind === 'window' && item.remaining && item.remaining.unit !== 'unknown'
                      ? formatAllowanceAmount(item.remaining, locale)
                      : value}
                  {:else if item.used}{m.allowances_used()} {formatAllowanceAmount(item.used, locale)}
                  {:else if item.limit}{m.allowances_limit()} {formatAllowanceAmount(item.limit, locale)}
                  {:else}{value}{/if}
                </span>
              </div>
              {#if percent != null}
                <Progress
                  value={Math.min(percent, 100)}
                  aria-label={label + ' ' + m.allowances_remaining()}
                  class={cn(
                    'h-1.5 bg-input',
                    risk === 3
                      ? '[&_[data-slot=progress-indicator]]:bg-destructive'
                      : risk > 0 && '[&_[data-slot=progress-indicator]]:bg-warning',
                  )} />
              {/if}
              <div class="flex flex-wrap items-center gap-x-4 gap-y-1 text-muted-foreground">
                {#if !special}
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
                {/if}
                {#if !model && guarded}
                  <span>{item.guarded ? m.allowances_guard_enabled() : m.allowances_guard_off()}</span>
                {/if}
                {#if item.reset_at != null}
                  <span class="@xl:ms-auto"><AllowanceReset at={item.reset_at} /></span>
                {/if}
              </div>
            </div>
          {/if}
        {/each}
      </div>
    {/if}
  {/each}
{/if}
