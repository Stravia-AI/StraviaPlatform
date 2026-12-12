<script lang="ts">
import { page } from '$app/state'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import * as m from '#lib/paraglide/messages.js'
import { capabilitiesQueryOptions } from '#lib/admin-client.js'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import PageHeader from '#lib/components/page-header.svelte'
import ProjectAdvancedFeaturesTab from '#lib/components/project-advanced-features-tab.svelte'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import { Button } from '#lib/components/ui/button/index.js'

const currentProject = getProjectWorkspace()
const project = $derived(currentProject())
const extensions = ensureBuildExtensionsRegistered()
const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const feature = $derived(page.params.feature)
const extension = $derived(
  !feature &&
    extensions.activeProjectDetailTabs(capabilities).find((tab) => tab.view === page.url.searchParams.get('view')),
)
</script>

<svelte:head><title>{m.projects_tab_features()} · {project.name} · Stravia</title></svelte:head>
<div class="route-page">
  <PageHeader title={extension ? extension.label() : m.projects_tab_features()} description={project.name} />
  {#if feature || extension}
    <Button class="self-start" variant="outline" size="sm" href={resolve(projectPath(project.id, 'features'))}>
      <ArrowLeftIcon data-icon="inline-start" />{m.projects_tab_features()}
    </Button>
  {/if}
  {#if extension}
    {#await extension.component() then mod}
      {@const ExtensionComponent = mod.default}
      <ExtensionComponent {project} {capabilities} />
    {/await}
  {:else}
    <div class="max-w-3xl space-y-6">
      {#key feature}
        <ProjectAdvancedFeaturesTab {project} {capabilities} {feature} />
      {/key}
      {#if !feature}
        <ExtensionSlot slot="project-detail:tabs" {capabilities} props={{ project, capabilities }} />
      {/if}
    </div>
  {/if}
</div>
