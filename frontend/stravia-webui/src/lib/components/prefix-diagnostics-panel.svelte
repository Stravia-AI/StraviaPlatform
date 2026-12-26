<script lang="ts">
import { diagnosticMode, type DiagnosticMode } from '#lib/observation-diagnostic-mode.js'
import { formatPrefixDiagnostics, simplePrefixSummary } from '#lib/observation-prefix-diagnostics.js'
import * as m from '#lib/paraglide/messages.js'
import type { ConfirmedUsage, PrefixDiagnosticsCheckpoint } from '#lib/types/observation.js'
import DiagnosticCacheUsage from './diagnostic-cache-usage.svelte'
import DiagnosticModeSwitch from './diagnostic-mode-switch.svelte'

interface Props {
  diagnostics: PrefixDiagnosticsCheckpoint
  mode?: DiagnosticMode
  usage?: ConfirmedUsage
  attemptLabel?: string
  class?: string
}

let { diagnostics, mode, usage, attemptLabel, class: className }: Props = $props()
const simple = $derived((mode ?? $diagnosticMode) === 'simple')
const formatted = $derived(formatPrefixDiagnostics(diagnostics))
const summary = $derived(simplePrefixSummary(diagnostics))
</script>

<section class={['flex min-w-0 flex-col gap-2 text-xs tabular-nums', className]} data-prefix-diagnostics="">
  <header class="flex flex-wrap items-center gap-x-5 gap-y-2">
    <h4 class="font-semibold">
      {simple ? m.observation_diag_title() : m.observation_prefix_diagnostics_title()}
      {attemptLabel ?? ''}
    </h4>
    {#if usage}<DiagnosticCacheUsage {usage} />{/if}
    {#if !mode}<DiagnosticModeSwitch />{/if}
  </header>
  {#if simple}
    <dl class="flex flex-col gap-2">
      <div>
        <dt>{m.observation_diag_history()}</dt>
        <dd>{summary.context}</dd>
      </div>
      <div>
        <dt>{m.observation_diag_compat()}</dt>
        <dd
          class="flex flex-wrap gap-1.5"
          title={diagnostics.mid_conv_system_downgraded_count == null ? m.observation_diag_unmeasured() : undefined}>
          {#if summary.changes.length}
            {#each summary.changes as change (change)}<span class="text-warning">{change}</span>{/each}
          {:else}<span>{m.observation_diag_unchanged()}</span>{/if}
        </dd>
      </div>
    </dl>
  {:else}
    {#each [{ key: 'layer1', title: m.observation_prefix_diagnostics_layer1_title(), items: formatted.layer1 }, { key: 'layer2', title: m.observation_prefix_diagnostics_layer2_title(), items: formatted.layer2 }] as layer (layer.key)}
      <h5 class="border-t pt-2 font-medium">{layer.title}</h5>
      <dl class="flex flex-wrap gap-x-5 gap-y-2" data-prefix-layer={layer.key}>
        {#each layer.items as item (item.key)}
          <div title={item.key}>
            <dt>{item.label}</dt>
            <dd
              class={[
                item.technical && 'font-technical',
                item.warning
                  ? 'text-warning'
                  : (item.muted ||
                      item.value === '0' ||
                      item.value === '#0' ||
                      item.value === m.observation_prefix_diagnostics_no()) &&
                    'text-muted-foreground',
              ]}>
              {item.value}
            </dd>
          </div>
        {/each}
      </dl>
    {/each}
    <p class="text-muted-foreground">{m.observation_prefix_diagnostics_note()}</p>
  {/if}
</section>

<style>
dl > div {
  display: flex;
  align-items: baseline;
  min-width: 0;
  gap: 0.5rem;
}
dt {
  flex: none;
  color: var(--muted-foreground);
}
dd {
  min-width: 0;
  overflow-wrap: anywhere;
}
</style>
