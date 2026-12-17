<script lang="ts">
import { resolve } from '$app/paths'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import HistoryIcon from '@lucide/svelte/icons/history'
import * as m from '#lib/paraglide/messages.js'
import { featureTemplates } from '#lib/feature-templates.js'
import { projectPath } from '#lib/project-workspace.js'
import type { EffectiveProjectConfigView, FeatureOverrideMode } from '#lib/types.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'

let { effective }: { effective: EffectiveProjectConfigView } = $props()
const id = $derived(effective.project_id)
const entries = $derived({
  '/web-search': [[effective.web_search]],
  '/media-understanding': [
    [effective.media_understanding.image, m.projects_features_media_image_title()],
    [effective.media_understanding.audio, m.projects_features_media_audio_title()],
  ],
  '/media-generation': [
    [effective.media_generation.image, m.projects_features_gen_image_title()],
    [effective.media_generation.speech, m.projects_features_gen_speech_title()],
  ],
  '/reversible-redaction': [[effective.reversible_redaction]],
} as const)
</script>

{#snippet status(view: { mode: FeatureOverrideMode; effective: { enabled: boolean } }, label?: string)}
  <div class="flex min-w-0 flex-wrap items-center gap-x-4 gap-y-1 text-sm">
    {#if label}<span class="min-w-0 flex-1 text-muted-foreground">{label}</span>{/if}
    <div class="ms-auto flex items-center gap-4">
      <span class={view.mode === 'override' ? 'text-xs text-primary' : 'text-xs text-muted-foreground'}>
        {view.mode === 'override' ? m.projects_features_mode_override() : m.projects_features_mode_inherit()}
      </span>
      <StatusIndicator
        compact
        class="min-w-14"
        label={view.effective.enabled ? m.common_enabled_status() : m.common_disabled_status()}
        tone={view.effective.enabled ? 'healthy' : 'neutral'} />
    </div>
  </div>
{/snippet}

<nav class="@container divide-y border-y" aria-label={m.projects_tab_features()}>
  {#each featureTemplates as template (template.href)}
    <a
      class="feature-link"
      class:single={entries[template.href].length === 1}
      href={resolve(projectPath(id, `features${template.href}`))}>
      <template.icon class="size-4 text-muted-foreground" />
      <h2 class="min-w-0 text-sm font-medium">{template.label()}</h2>
      <div class="col-span-2 col-start-1 grid min-w-0 gap-2 @lg:col-span-1 @lg:col-start-3">
        {#each entries[template.href] as [view, label] (label)}
          {@render status(view, label)}
        {/each}
      </div>
      <ChevronRightIcon class="col-start-3 row-start-1 size-4 text-muted-foreground @lg:col-start-4" />
    </a>
  {/each}
  <a class="feature-link single" href={resolve(projectPath(id, 'api-keys?focus=history-recall'))}>
    <HistoryIcon class="size-4 text-muted-foreground" />
    <h2 class="text-sm font-medium">{m.api_key_editor_history_recall()}</h2>
    <span class="col-start-2 text-xs text-muted-foreground @lg:col-start-3 @lg:text-end">{m.api_keys_api_keys()}</span>
    <ChevronRightIcon class="col-start-3 row-start-1 size-4 text-muted-foreground @lg:col-start-4" />
  </a>
</nav>

<style>
.feature-link {
  display: grid;
  grid-template-columns: 1rem minmax(0, 1fr) 1rem;
  align-items: center;
  gap: 0.75rem;
  padding: 1rem 0.25rem;
  overflow-wrap: anywhere;
  transition: background-color 140ms;
}
.feature-link:hover {
  background-color: color-mix(in srgb, var(--muted) 40%, transparent);
}
@container (width < 32rem) {
  .single {
    grid-template-columns: 1rem minmax(0, 1fr) auto 1rem;
    column-gap: 0.5rem;
  }
  .single > :is(div, span) {
    grid-column: 3;
  }
  .single > :global(svg:last-child) {
    grid-column: 4;
  }
}
@container (min-width: 32rem) {
  .feature-link {
    grid-template-columns: 1rem minmax(0, 30%) minmax(0, 1fr) 1rem;
    padding: 1.125rem 0.75rem;
  }
}
</style>
