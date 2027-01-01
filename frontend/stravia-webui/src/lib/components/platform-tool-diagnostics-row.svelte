<script lang="ts">
import type { Snippet } from 'svelte'
import type { ToolDiagnosticsLinkProps } from '#lib/extensions/registry.js'
import * as m from '#lib/paraglide/messages.js'
import { formatPlatformToolDiagnostics } from '#lib/observation-worker.js'
import type { PlatformToolDiagnostics } from '#lib/types/observation.js'

interface Props {
  resource?: ToolDiagnosticsLinkProps | null
  links?: Snippet<[ToolDiagnosticsLinkProps]>
  diagnostics?: PlatformToolDiagnostics | null
  workerNames?: ReadonlyMap<string, string>
  class?: string
}

let { diagnostics, resource, links, workerNames, class: className }: Props = $props()

const formatted = $derived(formatPlatformToolDiagnostics(diagnostics, workerNames))
const details = $derived(
  formatted
    ? [formatted.stageLabel, formatted.reasonLabel, formatted.attemptsLabel, formatted.bytesLabel].filter(
        (item): item is string => item != null,
      )
    : [],
)
</script>

{#if formatted || resource}
  <div class={['tool-diag-row', className]} data-tool-diagnostics="" data-location-tone={formatted?.locationTone}>
    {#if resource}
      <span class="tool-diag-location">
        {resource.slug ? m.observation_tool_diag_skill() : m.observation_tool_diag_skill_index()}
      </span>
      {#if resource.slug}<span class="tool-diag-meta">{resource.slug}</span>{/if}
      {@render links?.(resource)}
    {/if}
    {#if formatted?.locationLabel}
      <span class="tool-diag-location" data-tone={formatted.locationTone}>{formatted.locationLabel}</span>
    {/if}
    {#each details as detail (detail)}
      <span class="tool-diag-meta">{detail}</span>
    {/each}
  </div>
{/if}

<style>
.tool-diag-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.25rem 0.45rem;
  font-family: var(--font-technical);
  font-size: 0.75rem;
  line-height: 1.45;
  font-variant-numeric: tabular-nums;
  color: var(--muted-foreground);
}
.tool-diag-location {
  display: inline-flex;
  align-items: center;
  border-radius: 4px;
  border: 1px solid var(--border);
  background: var(--muted);
  padding: 0 0.375rem;
  color: var(--foreground);
  font-weight: 500;
}
.tool-diag-location[data-tone='worker'] {
  border-color: color-mix(in oklch, var(--brand) 32%, var(--border));
  background: color-mix(in oklch, var(--brand) 10%, var(--background));
  color: var(--brand);
}
.tool-diag-location[data-tone='fallback'] {
  border-color: color-mix(in oklch, var(--warning) 40%, var(--border));
  background: color-mix(in oklch, var(--warning) 12%, var(--background));
  color: var(--warning);
}
.tool-diag-meta {
  min-width: 0;
  overflow-wrap: anywhere;
}
.tool-diag-meta::before {
  content: '·';
  margin-inline-end: 0.45rem;
  color: var(--muted-foreground);
  opacity: 0.55;
}
.tool-diag-row > .tool-diag-meta:first-child::before {
  display: none;
}
</style>
