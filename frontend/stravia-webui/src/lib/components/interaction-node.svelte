<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { Handle, Position, type NodeProps } from '@xyflow/svelte'
import InteractionChainName from './interaction-chain-name.svelte'
import { getInteractionCanvasState } from '#lib/interaction-canvas-context.js'
import InteractionPreview from './interaction-preview.svelte'

import { formatLogTime, formatDuration } from '#lib/format.js'
import { separateInputTokens } from '#lib/stats-chart.js'
import UsageCount from './usage-count.svelte'
import { hasHistoricalFailure, interactionDisplayStatus } from '#lib/observation-chain-visibility.js'
import { observationEmptyOutputLabel, observationStatusLabel } from '#lib/observation-labels.js'
import { INPUT_SEPARATOR, OUTPUT_SEPARATOR } from '#lib/observation-separators.js'
import type { InteractionNodeData } from '#lib/types.js'

type InteractionNode = import('@xyflow/svelte').Node<InteractionNodeData, 'interaction'>
let { data, selected }: NodeProps<InteractionNode> = $props()

const canvas = getInteractionCanvasState()
const interaction = $derived(data.interaction)
const group = $derived(canvas?.expanded.get(interaction.id))
const tier = $derived(canvas?.zoomTier ?? 'detail')
const previews = $derived(tier !== 'overview')
let requested = $state<'input' | 'output'>()
function dismiss() {
  requested = undefined
}
const turn = $derived(canvas?.turns.get(interaction.id)?.number)
const duration = $derived(formatDuration(interaction.last_active_at - interaction.started_at))
const highlighted = $derived(canvas?.highlightedId === interaction.id)
const title = $derived(interaction.first_model_display_name?.trim() || interaction.first_route_id)
const displayStatus = $derived(interactionDisplayStatus(interaction))
const statusLabel = $derived(observationStatusLabel(displayStatus))
const historicalFailure = $derived(hasHistoricalFailure(interaction))
const cardLabel = $derived(
  historicalFailure
    ? m.observation_interaction_previous_failure_label({ title, status: statusLabel })
    : m.observation_interaction_card_label({ title, status: statusLabel }),
)
const contextLabel = $derived.by(() => {
  const events = interaction.context_events ?? []
  if (events.some((event) => event.kind === 'compaction_operation')) return m.observation_compaction_operation()
  if (events.some((event) => event.kind === 'native_compaction_associated')) return m.observation_ancestry_native()
  return ''
})
const outputProps = $derived({
  liveText: selected ? data.outputPreview?.text : undefined,
  contextLabel,
  active: selected && data.outputActive,
  textStart: selected ? data.outputPreview?.start : 0,
  snapshotKey: data.outputSnapshotKey,
})
const usage = $derived([
  [
    m.observation_usage_input(),
    separateInputTokens(interaction.usage.input_tokens, interaction.usage.cache_write_tokens),
  ],
  [m.observation_usage_output(), interaction.usage.output_tokens],
  [m.observation_usage_cache_read(), interaction.usage.cache_read_tokens],
  [m.observation_usage_cache_write(), interaction.usage.cache_write_tokens],
] as const)
</script>

<Handle type="target" position={Position.Top} class="observation-handle" aria-hidden="true" />
<article
  class={[
    'interaction-card',
    (selected || highlighted) && 'node-selected',
    data.onSelectedPath && 'node-spine',
    data.subdued && !highlighted && 'node-subdued',
  ]}
  data-zoom-tier={tier}
  data-status={displayStatus}
  data-issue={historicalFailure || interaction.observation_gap || undefined}
  aria-label={cardLabel}>
  {#if group}
    <button
      type="button"
      class="collapse-group nodrag nopan"
      onclick={(event) => {
        event.stopPropagation()
        canvas?.collapse(interaction.id)
      }}>
      {m.observation_collapse_group(group)}
    </button>
  {/if}
  <header class="flex h-10 min-w-0 shrink-0 items-start justify-between gap-3">
    <div class="min-w-0">
      <div class="flex items-center gap-1.5">
        <strong class="turn">T{turn}</strong>
        {#if tier !== 'overview'}<time
            class="font-technical block truncate text-[11px] text-muted-foreground tabular-nums"
            datetime={new Date(interaction.started_at).toISOString()}>
            {formatLogTime(interaction.started_at)}
          </time>{/if}
      </div>
      <div class="mt-1 flex items-center gap-1.5">
        <h3 class="font-structural truncate text-sm font-semibold">{title}</h3>
        <InteractionChainName item={interaction} name={canvas?.chainNames.get(interaction.root_id)} />
      </div>
    </div>
    <div class="status-group">
      <span class="status-label" data-status={displayStatus}>
        <span class="status-dot" aria-hidden="true"></span>{statusLabel}
      </span>
      {#if historicalFailure}
        <span class="historical-failure-label">
          <span class="historical-failure-mark" aria-hidden="true"></span>{m.observation_previous_request_failed()}
        </span>
      {/if}
    </div>
  </header>

  {#if previews}
    <InteractionPreview
      interactionId={interaction.id}
      summary={interaction.input}
      separator={INPUT_SEPARATOR}
      label={m.observation_card_input()}
      emptyLabel={m.observation_input_not_recorded()} />
  {:else}
    <div class="summary-actions">
      {#each ['input', 'output'] as side (side)}
        {@const output = side === 'output'}
        {@const label = output ? m.observation_card_output() : m.observation_card_input()}
        {#if requested === side}
          <InteractionPreview
            interactionId={interaction.id}
            summary={output ? interaction.output : interaction.input}
            separator={output ? OUTPUT_SEPARATOR : INPUT_SEPARATOR}
            {label}
            {...output ? outputProps : {}}
            tail={output}
            emptyLabel={output ? observationEmptyOutputLabel(interaction) : m.observation_input_not_recorded()}
            onDismiss={dismiss} />
        {:else}
          <button
            class="preview-action"
            aria-label={label}
            onclick={(event) => {
              event.stopPropagation()
              requested = output ? 'output' : 'input'
            }}>
            {output ? m.observation_usage_output() : m.observation_usage_input()}
          </button>
        {/if}
      {/each}
    </div>
    <strong class="duration">{duration}</strong>
  {/if}
  {#if tier !== 'overview'}
    <div class="usage-grid" aria-label={m.observation_confirmed_usage()}>
      {#each usage as item (item[0])}
        <span class="usage-item" title={item[0]}>
          <span>{item[0]}</span>
          <strong title={item[1] == null ? m.observation_usage_unknown() : undefined}>
            <UsageCount value={item[1]} digits={3} />
          </strong>
        </span>
      {/each}
    </div>
  {/if}
  {#if previews}
    <InteractionPreview
      interactionId={interaction.id}
      summary={interaction.output}
      separator={OUTPUT_SEPARATOR}
      label={m.observation_card_output()}
      emptyLabel={observationEmptyOutputLabel(interaction)}
      {...outputProps}
      tail />
  {/if}
</article>
<Handle type="source" position={Position.Bottom} class="observation-handle" aria-hidden="true" />

<style>
:global(.observation-handle) {
  width: 1px;
  height: 1px;
  border: 0;
  opacity: 0;
}
.interaction-card {
  width: 100%;
  height: 100%;
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--card);
  padding: 0.85rem;
  color: var(--card-foreground);
  box-shadow: var(--shadow-sm);
  transition:
    border-color 120ms ease,
    opacity 120ms ease,
    box-shadow 120ms ease;
}
.collapse-group {
  flex: none;
  align-self: center;
  margin: 8px 0;
  height: 32px;
  padding: 0 12px;
  font-size: 13px;
  line-height: 1.1;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--secondary);
  color: var(--secondary-foreground);
  cursor: pointer;
}
.collapse-group:hover {
  background: var(--accent);
}
[data-zoom-tier='summary'] .collapse-group {
  margin: 0;
  height: 48px;
  font-size: 20px;
}
[data-zoom-tier='overview'] .collapse-group {
  margin: 0;
  padding: 0;
  width: 100%;
  height: 88px;
  font-size: 36px;
}
[data-zoom-tier='overview']:has(.collapse-group) .turn {
  font-size: 32px;
}
.turn,
.duration {
  font-family: var(--font-technical);
  font-variant-numeric: tabular-nums;
}
.turn {
  font-size: 11px;
  color: var(--brand);
}
.summary-actions {
  display: flex;
  gap: 8px;
  margin-top: auto;
}
.summary-actions :global(.preview-action) {
  font-size: 20px;
  line-height: 32px;
  background: var(--card);
  color: var(--brand);
  border-radius: var(--radius);
  flex: 1;
  cursor: pointer;
}
.duration {
  margin: auto;
  font-size: 1.5rem;
}
[data-zoom-tier='overview'] {
  --tone: var(--muted-foreground);
  background: color-mix(in oklab, var(--tone) 17%, var(--card));
  border-top: 16px solid var(--tone);
  justify-content: space-between;
}
[data-zoom-tier='overview'][data-status='running'] {
  --tone: var(--success);
}
[data-zoom-tier='overview'][data-status='waiting_client'] {
  --tone: var(--warning);
}
[data-zoom-tier='overview']:is([data-status='failed'], [data-issue]) {
  --tone: var(--destructive);
}
[data-zoom-tier='overview'] header {
  height: auto;
  flex-direction: column;
  gap: 6px;
}
[data-zoom-tier='overview'] header > div {
  max-width: 100%;
}
[data-zoom-tier='overview'] .turn {
  font-size: 48px;
  line-height: 1;
  color: inherit;
}
[data-zoom-tier='overview'] .status-label {
  font-size: 22px;
  line-height: 1.15;
}
[data-zoom-tier='overview'] .status-dot {
  width: 20px;
  height: 20px;
}
[data-zoom-tier='summary'] .usage-item strong {
  font-size: 1rem;
}
.node-selected,
.node-spine {
  border-color: var(--brand);
  box-shadow:
    0 0 0 1px color-mix(in oklab, var(--brand) 28%, transparent),
    var(--shadow);
}
.node-subdued {
  opacity: 0.42;
}
.status-group {
  display: flex;
  min-width: 0;
  flex: none;
  flex-direction: column;
  align-items: flex-end;
  gap: 0.2rem;
}
.status-label {
  display: inline-flex;
  flex: none;
  align-items: center;
  gap: 0.35rem;
  font-size: 0.7rem;
  font-weight: 600;
}
.status-dot {
  width: 0.48rem;
  height: 0.48rem;
  border-radius: 999px;
  background: var(--muted-foreground);
}
[data-status='running'] .status-dot {
  background: var(--success);
  animation: observation-breathe 1.8s ease-in-out infinite;
}
[data-status='waiting_client'] .status-dot {
  background: var(--warning);
}
[data-status='failed'] .status-dot {
  border-radius: 1px;
  transform: rotate(45deg);
  background: var(--destructive);
}
.historical-failure-label {
  display: inline-flex;
  align-items: center;
  gap: 0.3rem;
  color: var(--muted-foreground);
  font-size: 0.65rem;
  font-weight: 500;
  white-space: nowrap;
}
.historical-failure-mark {
  width: 0.38rem;
  height: 0.38rem;
  border-radius: 1px;
  background: var(--destructive);
  transform: rotate(45deg);
}
.usage-grid {
  font-variant-numeric: tabular-nums;
  display: grid;
  grid-template-columns: repeat(4, minmax(0, 1fr));
  border-block: 1px solid var(--border);
  padding-block: 0.4rem;
}
.usage-item {
  min-width: 0;
  border-inline-start: 1px solid var(--border);
  padding-inline: 0.3rem;
  text-align: center;
  font-family: var(--font-technical);
  font-size: 0.58rem;
  color: var(--muted-foreground);
}
.usage-item:first-child {
  border-inline-start: 0;
}
.usage-item strong {
  display: block;
  overflow: hidden;
  color: var(--foreground);
  font-size: 0.68rem;
  font-weight: 500;
  text-overflow: ellipsis;
}
@keyframes observation-breathe {
  50% {
    opacity: 0.3;
    transform: scale(0.72);
  }
}
@media (prefers-reduced-motion: reduce) {
  [data-status='running'] .status-dot {
    animation: none;
  }
  .interaction-card {
    transition: none;
  }
}
</style>
