<script lang="ts" module>
import BoxesIcon from '@lucide/svelte/icons/boxes'
import index from '../../assets/model-labs/index.json'
import { modelLabKey } from '#lib/model-lab-key.js'

const labs: Readonly<Record<string, string>> = index
const logos = import.meta.glob<string>('../../assets/model-labs/*.svg', {
  eager: true,
  query: '?url&no-inline',
  import: 'default',
})

function modelLogo(modelId: string) {
  const key = modelLabKey(modelId)
  if (!Object.hasOwn(labs, key)) return
  return logos[`../../assets/model-labs/${labs[key]}.svg`]
}
</script>

<script lang="ts">
import './provider-mark.css'
let { modelId }: { modelId: string } = $props()
const src = $derived(modelLogo(modelId))
let failed = $state<string>()
</script>

{#if src && failed !== src}
  <span class="route-provider-mark size-7" aria-hidden="true">
    <img {src} alt="" loading="lazy" decoding="async" onerror={() => (failed = src)} />
  </span>
{:else}
  <span class="flex size-7 shrink-0 items-center justify-center rounded-md bg-accent text-primary" aria-hidden="true">
    <BoxesIcon class="size-4" />
  </span>
{/if}
