<script lang="ts">
import type { ComponentProps } from 'svelte'
import ObservationInspectorContent from '#lib/components/observation-inspector-content.svelte'
import ObservationInspectorFrame from '#lib/components/observation-inspector-frame.svelte'

type Props = Omit<ComponentProps<typeof ObservationInspectorFrame>, 'children'> &
  Omit<ComponentProps<typeof ObservationInspectorContent>, 'activeTab'>
let {
  selection,
  canvas,
  width,
  containerWidth,
  onwidthchange,
  onwidthcommit,
  onclose,
  portalTarget,
  ...content
}: Props = $props()
let activeTab = $state('timeline')
</script>

<ObservationInspectorFrame
  {selection}
  {canvas}
  {width}
  {containerWidth}
  {onwidthchange}
  {onwidthcommit}
  {onclose}
  {portalTarget}>
  <ObservationInspectorContent {...content} bind:activeTab {onclose} />
</ObservationInspectorFrame>
