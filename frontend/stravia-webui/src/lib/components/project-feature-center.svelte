<script lang="ts">
import { resolve } from '$app/paths'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import * as m from '#lib/paraglide/messages.js'
import { projectPath } from '#lib/project-workspace.js'
import type { EffectiveProjectConfigView, FeatureOverrideMode } from '#lib/types.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'

let { effective }: { effective: EffectiveProjectConfigView } = $props()
const id = $derived(effective.project_id)
</script>

{#snippet status(view: { mode: FeatureOverrideMode; effective: { enabled: boolean } }, label?: string)}
  <div class="flex flex-wrap items-center gap-2 text-sm">
    {#if label}<span class="me-auto text-muted-foreground">{label}</span>{/if}
    <Badge variant={view.mode === 'override' ? 'default' : 'secondary'}>
      {view.mode === 'override' ? m.projects_features_mode_override() : m.projects_features_mode_inherit()}
    </Badge>
    <StatusIndicator
      compact
      label={view.effective.enabled ? m.common_enabled_status() : m.common_disabled_status()}
      tone={view.effective.enabled ? 'healthy' : 'neutral'} />
  </div>
{/snippet}

{#snippet item(path: string, title: string, details: import('svelte').Snippet)}
  <a
    class="flex items-center gap-4 px-4 py-4 transition-colors hover:bg-muted/50 focus-visible:outline-ring"
    href={resolve(projectPath(id, path))}>
    <div class="min-w-0 flex-1 space-y-2">
      <h2 class="text-sm font-medium">{title}</h2>
      {@render details()}
    </div>
    <ChevronRightIcon class="size-4 shrink-0 text-muted-foreground" />
  </a>
{/snippet}

<p class="text-sm text-muted-foreground">{m.projects_features_description()}</p>
<div class="divide-y rounded-lg border">
  {#snippet search()}{@render status(effective.web_search)}{/snippet}
  {@render item('features/web-search', m.web_search_title(), search)}
  {#snippet understanding()}
    {@render status(effective.media_understanding.image, m.projects_features_media_image_title())}
    {@render status(effective.media_understanding.audio, m.projects_features_media_audio_title())}
  {/snippet}
  {@render item('features/media-understanding', m.media_understanding_title(), understanding)}
  {#snippet generation()}
    {@render status(effective.media_generation.image, m.projects_features_gen_image_title())}
    {@render status(effective.media_generation.speech, m.projects_features_gen_speech_title())}
  {/snippet}
  {@render item('features/media-generation', m.media_generation_title(), generation)}
  {#snippet protection()}{@render status(effective.reversible_redaction)}{/snippet}
  {@render item('features/reversible-redaction', m.reversible_redaction_title(), protection)}
  {#snippet historyRecall()}<p class="text-sm text-muted-foreground">{m.projects_features_history()}</p>{/snippet}
  {@render item('api-keys?focus=history-recall', m.api_key_editor_history_recall(), historyRecall)}
</div>
