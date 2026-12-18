<script lang="ts">
import { resolve } from '$app/paths'
import type { Snippet } from 'svelte'
import ProjectIcon from '#lib/components/project-icon.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import * as Item from '#lib/components/ui/item/index.js'
import * as m from '#lib/paraglide/messages.js'
import type { Project } from '#lib/types.js'

let {
  project,
  href,
  badges,
  summary,
}: {
  project: Project
  href: string
  /** Non-interactive project state. Actions belong beside the link. */
  badges?: Snippet
  summary?: Snippet
} = $props()
const id = $props.id()
const stateId = id + '-state'
</script>

<a
  data-row-primary
  href={resolve(href)}
  class="block w-full min-w-0"
  aria-label={project.name}
  aria-describedby="{stateId} {id}">
  <Item.Root size="xs" class="flex-nowrap border-0 p-0">
    <Item.Media variant="icon" class="size-7 rounded-md border bg-accent text-primary">
      <ProjectIcon icon={project.icon} class="size-4" />
    </Item.Media>
    <Item.Content>
      <Item.Title>
        <span class="min-w-0">{project.name}</span>
        <div id={stateId} class="contents">
          {@render badges?.()}
          {#if project.is_default}<Badge variant="secondary">{m.projects_default_badge()}</Badge>{/if}
        </div>
      </Item.Title>
      <div {id} class="contents">
        {#if project.description}<Item.Description>{project.description}</Item.Description>{/if}
        {@render summary?.()}
      </div>
    </Item.Content>
  </Item.Root>
</a>
