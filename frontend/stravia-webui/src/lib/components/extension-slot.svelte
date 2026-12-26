<script lang="ts" generics="S extends ExtensionSlotName">
import {
  ensureBuildExtensionsRegistered,
  type ExtensionSlotName,
  type ExtensionSlotPropsMap,
} from '#lib/extensions/index.js'

type Props = { slot: S; capabilities: readonly string[]; class?: string } & (ExtensionSlotPropsMap[S] extends Record<
  string,
  never
>
  ? { props?: never }
  : { props: ExtensionSlotPropsMap[NoInfer<S>] })

let { slot, capabilities, props: slotProps, class: className = '' }: Props = $props()

const extensions = ensureBuildExtensionsRegistered()
const contributions = $derived(extensions.activeSlots(capabilities, slot))
// Only the two empty slots can omit props; TS cannot narrow a conditional generic here.
const emptyProps = {} as ExtensionSlotPropsMap[S]
const componentProps = $derived(slotProps ?? emptyProps)
</script>

{#if contributions.length > 0}
  <div class={['flex min-w-0 flex-col gap-4', className]} data-extension-slot={slot}>
    {#each contributions as item (item)}
      {#await item.component() then mod}
        <mod.default {...componentProps} />
      {:catch}
        <!-- Optional chunks must not block the host page. -->
      {/await}
    {/each}
  </div>
{/if}
