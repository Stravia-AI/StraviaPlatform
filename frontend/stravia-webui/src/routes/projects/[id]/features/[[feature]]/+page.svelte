<script lang="ts">
import { page } from '$app/state'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import * as m from '#lib/paraglide/messages.js'
import { featureTemplates } from '#lib/feature-templates.js'
import { capabilitiesQueryOptions } from '#lib/admin-client.js'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import ProjectAdvancedFeaturesTab from '#lib/components/project-advanced-features-tab.svelte'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import { Button } from '#lib/components/ui/button/index.js'

const currentProject = getProjectWorkspace()
const project = $derived(currentProject())
const extensions = ensureBuildExtensionsRegistered()
const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const feature = $derived(page.params.feature)
const isRedaction = $derived(feature === 'reversible-redaction')
const extension = $derived(
  !feature &&
    extensions.activeProjectDetailTabs(capabilities).find((tab) => tab.view === page.url.searchParams.get('view')),
)
const title = $derived(
  extension
    ? extension.label()
    : (featureTemplates.find((template) => template.href === `/${feature}`)?.label() ?? m.projects_tab_features()),
)
</script>

<svelte:head><title>{title} · {project.name} · Stravia</title></svelte:head>
{#snippet back()}
  <Button
    variant="ghost"
    size="icon"
    class="-order-1 -ms-1"
    aria-label={m.projects_tab_features()}
    title={m.projects_tab_features()}
    href={resolve(projectPath(project.id, 'features'))}>
    <ArrowLeftIcon />
  </Button>
{/snippet}
<RoutePage
  variant={extension || isRedaction ? 'workspace' : 'settings'}
  class={isRedaction ? 'route-tabbed' : undefined}>
  <PageHeader {title} meta={feature || extension ? back : undefined} />
  {#if extension}
    {#await extension.component() then mod}
      {@const ExtensionComponent = mod.default}
      <ExtensionComponent {project} {capabilities} />
    {/await}
  {:else}
    <div class="flex flex-col gap-6">
      {#key feature}
        <ProjectAdvancedFeaturesTab {project} {capabilities} {feature} />
      {/key}
      {#if !feature}
        <ExtensionSlot slot="project-detail:tabs" {capabilities} props={{ project, capabilities }} />
      {/if}
    </div>
  {/if}
</RoutePage>
