<script lang="ts">
import { formatPrefixDiagnostics } from '#lib/observation-prefix-diagnostics.js'
import * as m from '#lib/paraglide/messages.js'
import type { PrefixDiagnosticsCheckpoint } from '#lib/types/observation.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import UsageCount from './usage-count.svelte'

interface Props {
  diagnostics: PrefixDiagnosticsCheckpoint
  cacheReadTokens?: number | null
  cacheWriteTokens?: number | null
  attemptLabel?: string
  class?: string
}

let { diagnostics, cacheReadTokens, cacheWriteTokens, attemptLabel, class: className }: Props = $props()

const formatted = $derived(formatPrefixDiagnostics(diagnostics))
const showCacheComparison = $derived(cacheReadTokens !== undefined || cacheWriteTokens !== undefined)
</script>

<section class={['prefix-diag', className]} data-prefix-diagnostics="">
  <header class="prefix-diag-head">
    <div class="prefix-diag-title-group">
      <h4 class="prefix-diag-title">{m.observation_prefix_diagnostics_title()}</h4>
      {#if attemptLabel}
        <Badge variant="outline" size="xs" class="font-technical">{attemptLabel}</Badge>
      {/if}
    </div>
    <div class="prefix-diag-badges">
      {#if formatted.affinitySourceLabel}
        <Badge variant="secondary" size="xs">{formatted.affinitySourceLabel}</Badge>
      {/if}
      {#if formatted.providerSwitched}
        <Badge variant="outline" size="xs" class="prefix-diag-switched-badge">
          {m.observation_prefix_diagnostics_provider_switched_badge()}
        </Badge>
      {/if}
    </div>
  </header>

  <p class="prefix-diag-note">{m.observation_prefix_diagnostics_note()}</p>

  {#if showCacheComparison}
    <div class="prefix-diag-layer" data-prefix-layer="cache">
      <div class="prefix-diag-layer-title">{m.observation_prefix_diagnostics_cache_section()}</div>
      <dl class="prefix-diag-grid">
        <div>
          <dt>{m.observation_usage_cache_read()}</dt>
          <dd><UsageCount value={cacheReadTokens ?? null} /></dd>
        </div>
        <div>
          <dt>{m.observation_usage_cache_write()}</dt>
          <dd><UsageCount value={cacheWriteTokens ?? null} /></dd>
        </div>
      </dl>
    </div>
  {/if}

  <div class="prefix-diag-layers">
    <div class="prefix-diag-layer" data-prefix-layer="layer1">
      <div class="prefix-diag-layer-title">{m.observation_prefix_diagnostics_layer1_title()}</div>
      <dl class="prefix-diag-grid">
        {#each formatted.layer1 as item (item.key)}
          <div>
            <dt>{item.label}</dt>
            <dd
              class={[
                item.technical && 'font-technical tabular-nums',
                item.muted && 'text-muted-foreground',
                item.warning && 'prefix-diag-warn',
              ]}>
              {item.value}
            </dd>
          </div>
        {/each}
      </dl>
    </div>

    <div class="prefix-diag-layer" data-prefix-layer="layer2">
      <div class="prefix-diag-layer-title">{m.observation_prefix_diagnostics_layer2_title()}</div>
      <dl class="prefix-diag-grid">
        {#each formatted.layer2 as item (item.key)}
          <div>
            <dt>{item.label}</dt>
            <dd
              class={[
                item.technical && 'font-technical tabular-nums',
                item.muted && 'text-muted-foreground',
                item.warning && 'prefix-diag-warn',
              ]}>
              {item.value}
            </dd>
          </div>
        {/each}
      </dl>
    </div>
  </div>
</section>

<style>
.prefix-diag {
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: color-mix(in oklch, var(--muted) 28%, var(--background));
  padding: 0.625rem 0.75rem;
  font-size: 0.75rem;
}
.prefix-diag-head {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 0.375rem 0.5rem;
}
.prefix-diag-title-group,
.prefix-diag-badges {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.375rem;
}
.prefix-diag-title {
  margin: 0;
  font-size: 0.75rem;
  font-weight: 600;
  color: var(--foreground);
}
.prefix-diag-note {
  margin: 0;
  font-size: 0.6875rem;
  line-height: 1.45;
  color: var(--muted-foreground);
}
.prefix-diag-layers {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(13rem, 1fr));
  gap: 0.5rem;
}
.prefix-diag-layer {
  display: flex;
  flex-direction: column;
  gap: 0.375rem;
  border: 1px solid color-mix(in oklch, var(--border) 75%, transparent);
  border-radius: 4px;
  background: var(--background);
  padding: 0.5rem 0.625rem;
}
.prefix-diag-layer-title {
  font-size: 0.6875rem;
  font-weight: 600;
  color: var(--muted-foreground);
}
.prefix-diag-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(7.5rem, 1fr));
  gap: 0.375rem 0.75rem;
  margin: 0;
}
.prefix-diag-grid > div {
  min-width: 0;
}
.prefix-diag-grid dt {
  font-size: 0.6875rem;
  color: var(--muted-foreground);
}
.prefix-diag-grid dd {
  margin: 0.0625rem 0 0;
  font-size: 0.75rem;
  color: var(--foreground);
  overflow-wrap: anywhere;
}
.prefix-diag-warn {
  color: var(--warning);
  font-weight: 500;
}
:global(.prefix-diag-switched-badge) {
  border-color: color-mix(in oklch, var(--warning) 45%, var(--border));
  background: color-mix(in oklch, var(--warning) 12%, var(--background));
  color: var(--warning);
}
</style>
