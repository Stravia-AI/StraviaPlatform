<script lang="ts">
import { resolve } from '$app/paths'
import * as Item from '#lib/components/ui/item/index.js'
import SettingsSection from '@dawnroof/ui/components/settings-section'
import type { SummarySlotContribution } from '#lib/extensions/registry.js'

interface Props {
  slotName: string
  contributions: SummarySlotContribution[]
  group?: { id: string; label: string; description?: string }
}

let { slotName, contributions, group }: Props = $props()

const items = $derived(
  contributions
    .map((item) => ({
      id: item.id,
      title: item.title?.().trim(),
      description: item.description?.().trim(),
      href: item.href,
    }))
    .filter((item) => item.title || item.description),
)
</script>

{#snippet summaries()}
  {#if items.length}
    <Item.Group data-extension-slot={slotName}>
      {#each items as item (item.id)}
        {#snippet content()}
          <Item.Content>
            {#if item.title}<Item.Title>{item.title}</Item.Title>{/if}
            {#if item.description}<Item.Description>{item.description}</Item.Description>{/if}
          </Item.Content>
        {/snippet}
        <div role="listitem" class="min-w-0 border-t" data-extension-contribution={item.id}>
          {#if item.href}
            {@const href = item.href}
            <Item.Root size="xs" class="px-0 text-brand underline-offset-4 hover:underline">
              {#snippet child({ props })}
                <a {...props} href={resolve(href)}>
                  {@render content()}
                </a>
              {/snippet}
            </Item.Root>
          {:else}
            <Item.Root size="xs" class="px-0">{@render content()}</Item.Root>
          {/if}
        </div>
      {/each}
    </Item.Group>
  {/if}
{/snippet}

{#if group}
  <SettingsSection id={group.id} title={group.label}>
    {#if group.description || items.length}
      <div class="flex min-w-0 flex-col gap-2 p-4" data-extension-settings-group={group.id}>
        {#if group.description}<p class="text-sm text-pretty text-muted-foreground">{group.description}</p>{/if}
        {@render summaries()}
      </div>
    {/if}
  </SettingsSection>
{:else}
  {@render summaries()}
{/if}
