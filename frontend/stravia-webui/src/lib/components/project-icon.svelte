<script lang="ts" module>
import BoxIcon from '@lucide/svelte/icons/box'
import CodeIcon from '@lucide/svelte/icons/code'
import FlaskConicalIcon from '@lucide/svelte/icons/flask-conical'
import FolderIcon from '@lucide/svelte/icons/folder'
import GlobeIcon from '@lucide/svelte/icons/globe'
import LayersIcon from '@lucide/svelte/icons/layers'
import OrbitIcon from '@lucide/svelte/icons/orbit'
import RocketIcon from '@lucide/svelte/icons/rocket'
import type { BuiltinProjectIcon, ProjectIcon } from '#lib/types.js'

const icons = {
  orbit: OrbitIcon,
  folder: FolderIcon,
  box: BoxIcon,
  code: CodeIcon,
  rocket: RocketIcon,
  globe: GlobeIcon,
  layers: LayersIcon,
  'flask-conical': FlaskConicalIcon,
} satisfies Record<BuiltinProjectIcon, typeof OrbitIcon>

function builtin(icon: ProjectIcon): icon is BuiltinProjectIcon {
  return Object.hasOwn(icons, icon)
}
</script>

<script lang="ts">
let { icon = 'orbit', class: className }: { icon?: ProjectIcon; class?: string } = $props()
</script>

{#if builtin(icon)}
  {@const Icon = icons[icon]}
  <Icon class={className} aria-hidden="true" />
{:else if icon.startsWith('data:image/png;base64,')}
  <img src={icon} alt="" class={className} />
{:else}
  <OrbitIcon class={className} aria-hidden="true" />
{/if}
