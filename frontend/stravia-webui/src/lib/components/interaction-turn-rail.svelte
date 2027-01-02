<script lang="ts">
import GitFork from '@lucide/svelte/icons/git-fork'
import Layers from '@lucide/svelte/icons/layers'
import * as m from '#lib/paraglide/messages.js'
import { abnormal, type Turn, type Capsule } from '#lib/interaction-spine-collapse.js'
import { interactionDisplayStatus, isActiveInteraction } from '#lib/observation-chain-visibility.js'
import { observationStatusLabel } from '#lib/observation-labels.js'

let {
  path,
  hidden,
  current,
  jump,
}: { path: Turn[]; hidden: ReadonlyMap<string, Capsule>; current?: string; jump: (id: string) => void } = $props()
const marks = $derived(
  path.filter((turn) => !hidden.has(turn.item.id) || hidden.get(turn.item.id)?.members[0] === turn),
)
function tooltip(turn: Turn) {
  const { item } = turn
  return [
    item.first_model_display_name || item.first_route_id,
    observationStatusLabel(interactionDisplayStatus(item)),
    item.failed_request && m.observation_previous_request_failed(),
    item.observation_gap && m.observation_event_observation_gap(),
    turn.children.length > 1 && m.observation_branch(),
    turn.boundary === 'native' && m.observation_ancestry_native(),
  ]
    .filter(Boolean)
    .join(' · ')
}
function showCurrent(element: HTMLElement) {
  // 展开改变前置刻度数量，即使当前轮次未变也要重新露出它。
  void marks.length
  const rail = element.parentElement
  if (!rail || rail.matches(':hover')) return
  const top = element.offsetTop
  const bottom = top + element.offsetHeight
  if (top < rail.scrollTop) rail.scrollTop = top
  else if (bottom > rail.scrollTop + rail.clientHeight) rail.scrollTop = bottom - rail.clientHeight
}
</script>

{#if path.length >= 3}
  <nav class="turn-rail nowheel" aria-label={m.observation_turn_rail()} title={m.observation_turn_help()}>
    {#each marks as turn (turn.item.id)}
      {@const capsule = hidden.get(turn.item.id)}
      {@const selected = turn.item.id === current || (!!current && !!capsule && hidden.get(current) === capsule)}
      <button
        class={[capsule && 'grouped', abnormal(turn.item) && 'issue', isActiveInteraction(turn.item) && 'live']}
        aria-current={selected ? 'step' : undefined}
        title={tooltip(turn)}
        onclick={() => jump(turn.item.id)}
        {@attach selected ? showCurrent : undefined}>
        <span>
          {#if turn.children.length > 1}<GitFork size={14} />{:else if turn.boundary === 'native'}<Layers
              size={14} />{:else}{capsule ? '⋮' : '·'}{/if}
        </span>T{turn.number}{#if capsule}–{capsule.members.at(-1)!.number}{/if}
      </button>
    {/each}
  </nav>
{/if}

<style>
.turn-rail {
  position: absolute;
  right: 1rem;
  top: 50%;
  transform: translateY(-50%);
  max-height: 70%;
  overflow: auto;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  padding: 4px;
  background: var(--card);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  box-shadow: var(--shadow-sm);
  z-index: 4;
}
button {
  display: flex;
  align-items: center;
  width: 100%;
  gap: 6px;
  min-height: 26px;
  padding: 0 6px;
  font: 12px var(--font-technical);
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
  cursor: pointer;
  color: var(--muted-foreground);
  border-radius: calc(var(--radius) / 2);
}
button span {
  display: grid;
  place-items: center;
  font-size: 16px;
  width: 14px;
}
.grouped {
  border-block: 1px dashed var(--border);
}
.live {
  color: var(--success);
}
.issue {
  color: var(--destructive);
  font-weight: bold;
  text-decoration: underline;
}
button:is(:hover, [aria-current], :focus-visible) {
  background: var(--accent);
  box-shadow: inset 2px 0 var(--brand);
}
@container (width < 620px) {
  .turn-rail {
    display: none;
  }
}
</style>
