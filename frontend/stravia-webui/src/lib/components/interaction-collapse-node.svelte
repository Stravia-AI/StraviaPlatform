<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { Handle, Position } from '@xyflow/svelte'
import UnfoldVertical from '@lucide/svelte/icons/unfold-vertical'
import { getInteractionCanvasState } from '#lib/interaction-canvas-context.js'
import { capsuleSummary, type Capsule } from '#lib/interaction-spine-collapse.js'
import { formatTime, formatLogTime, formatCompactCount, formatExactCount } from '#lib/format.js'

let {
  data,
}: {
  data: {
    capsule: Capsule
    subdued: boolean
    onSelectedPath: boolean
    expand: (capsule: Capsule, keyboard: boolean) => void
  }
} = $props()
const canvas = getInteractionCanvasState()
const members = $derived(data.capsule.members)
const root = $derived(members[0].item.root_id)
const range = $derived(`T${members[0].number}–T${members.at(-1)!.number} · ${members.length}`)
const summary = $derived(capsuleSummary(members))
const title = $derived(
  `${range} · ${root}\n${formatLogTime(summary.start)} – ${formatLogTime(summary.end)}\n${formatExactCount(summary.tokens)} tokens · ${m.observation_tool_total({ count: summary.tools })}\n${summary.models}`,
)
</script>

<Handle type="target" position={Position.Top} class="observation-handle" aria-hidden="true" />
<button
  class={['capsule', 'nodrag', data.subdued && 'subdued', data.onSelectedPath && 'spine']}
  {title}
  data-zoom-tier={canvas?.zoomTier}
  style:--range-size={`${Math.min(38, Math.floor(388 / range.length))}px`}
  onclick={(event) => {
    event.stopPropagation()
    data.expand(data.capsule, event.detail === 0)
  }}>
  <span class="flex items-center gap-2">
    <strong>{range}</strong><span class="truncate">{canvas?.chainNames.get(root)}</span><UnfoldVertical
      size={15}
      class="ml-auto shrink-0" />
  </span>
  <span class="flex justify-between">
    <span>{formatTime(summary.start)}–{formatTime(summary.end)}</span><span>
      {formatCompactCount(summary.tokens)} tok
    </span>
  </span>
  <span class="flex justify-between gap-2">
    <span class="truncate">{summary.models}</span><span>{m.observation_tool_total({ count: summary.tools })}</span>
  </span>
</button>
<Handle type="source" position={Position.Bottom} class="observation-handle" aria-hidden="true" />

<style>
.capsule {
  width: 100%;
  height: 100%;
  display: grid;
  align-content: center;
  gap: 2px;
  white-space: nowrap;
  cursor: pointer;
  font: 11px/16px var(--font-technical);
  font-variant-numeric: tabular-nums;
  color: var(--muted-foreground);
  background: color-mix(in oklab, var(--primary) 5%, var(--card));
  border: 1px dashed var(--muted-foreground);
  border-radius: var(--radius);
  padding: 6px 12px;
  box-shadow: var(--shadow-sm);
  grid-template-columns: minmax(0, 1fr);
}
.capsule strong {
  font-size: 14px;
  color: var(--card-foreground);
}
.capsule[data-zoom-tier='overview'] {
  background: color-mix(in oklab, var(--primary) 16%, var(--card));
  border: 4px dashed var(--primary);
}
.capsule[data-zoom-tier='overview'] strong {
  font-size: var(--range-size);
  line-height: 1.2;
  margin: auto;
}
.capsule[data-zoom-tier='overview'] > span:not(:first-child),
.capsule[data-zoom-tier='overview'] .truncate,
.capsule[data-zoom-tier='overview'] :global(svg) {
  position: absolute;
  width: 1px;
  height: 1px;
  overflow: hidden;
  clip-path: inset(50%);
}
.capsule:is(:hover, :focus-visible, .spine) {
  outline: 2px solid var(--primary);
}
.subdued {
  opacity: 0.42;
}
</style>
