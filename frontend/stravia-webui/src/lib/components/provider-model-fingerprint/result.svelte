<script lang="ts">
import type { FingerprintStatusProjection } from '#lib/generated/admin/types.gen.js'
import * as m from '#lib/paraglide/messages.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { bankVersionLabel, bankVersionTitle, states, stateOf, reasons } from './state.js'
let { status }: { status: FingerprintStatusProjection } = $props()
const state = $derived(stateOf(status))
const scores = $derived(status.last_scores.slice(0, 3))
const previous = $derived(state === 'checking' && scores.length > 0)
const showProbability = $derived(scores.every((item) => item.probability != null))
const min = $derived(Math.min(0, ...scores.map((item) => item.score)))
const max = $derived(Math.max(0, ...scores.map((item) => item.score)))
</script>

<div class="flex items-center justify-between gap-2">
  <StatusIndicator
    tone={state === 'matched' ? 'healthy' : state === 'mismatch' ? 'warning' : 'neutral'}
    label={states[state]()} />
  {#if previous}<span class="text-xs text-muted-foreground">{m.fp_previous()}</span>{/if}
</div>
{#if state === 'inconclusive' && status.last_inconclusive_reason}
  <p class="border-s-2 ps-3 text-xs text-muted-foreground">{reasons[status.last_inconclusive_reason]()}</p>
{/if}
{#if scores.length}
  <div class="space-y-3 text-xs" class:opacity-60={previous}>
    <div class="flex justify-between gap-2 text-muted-foreground">
      <span>{m.fp_closest()}</span>
      <span>{showProbability ? m.fp_probability() : m.fp_score()}</span>
    </div>
    {#each scores as item (item.model_id)}
      {@const probability = showProbability ? item.probability : null}
      {@const fraction = probability ?? (max > min ? (item.score - min) / (max - min) : 0)}
      <div class="space-y-1.5">
        <div class="flex justify-between gap-2 tabular-nums">
          <span class="truncate font-technical" title={item.model_id}>{item.model_id}</span>
          <span class="shrink-0">
            {probability != null ? `${(probability * 100).toFixed(2)}%` : item.score.toFixed(4)}
          </span>
        </div>
        <div class="h-1 overflow-hidden rounded-full bg-muted" aria-hidden="true">
          <div class="h-full bg-brand/70" style:width={`${fraction * 100}%`}></div>
        </div>
      </div>
    {/each}
    <p class="text-muted-foreground">{m.fp_warning()}</p>
  </div>
{/if}
{#if status.last_checked_at_unix_ms != null}
  <dl
    class="divide-y text-xs [&>div]:flex [&>div]:justify-between [&>div]:gap-2 [&>div]:py-2 [&_dt]:shrink-0 [&_dt]:text-muted-foreground [&_dd]:text-end [&_dd]:wrap-anywhere">
    <div>
      <dt>{m.fp_time()}</dt>
      <dd>{formatLogTime(new Date(status.last_checked_at_unix_ms).toISOString(), localeState.current)}</dd>
    </div>
    {#if status.last_expected_target_id}<div>
        <dt>{m.fp_expected()}</dt>
        <dd>{status.last_expected_target_id}</dd>
      </div>{/if}
    <div>
      <dt>{m.fp_bank()}</dt>
      <dd title={bankVersionTitle(status.last_bank_version, status.last_bank_sha256)}>
        {bankVersionLabel(status.last_bank_version, localeState.current)}
      </dd>
    </div>
  </dl>
{/if}
