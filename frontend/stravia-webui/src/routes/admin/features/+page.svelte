<script lang="ts">
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import { admin, capabilitiesQueryOptions } from '#lib/admin-client.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import { adminPath } from '#lib/admin-workspace.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { featureTemplates } from '#lib/feature-templates.js'
import * as m from '#lib/paraglide/messages.js'
import { isPlainObject } from '#lib/view-state-storage.js'

const capabilities = createQuery(() => capabilitiesQueryOptions())
const projects = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list, staleTime: 0 }))
const search = createQuery(() => ({
  queryKey: ['web-search-config'],
  queryFn: admin.webSearch.config.get,
  staleTime: 0,
}))
const understanding = createQuery(() => ({
  queryKey: ['media-understanding-config'],
  queryFn: admin.mediaUnderstanding.get,
}))
const generation = createQuery(() => ({
  queryKey: ['media-generation-config'],
  queryFn: admin.mediaGeneration.config.get,
}))
const settingKey = 'reversible_redaction_enabled'
const protection = createQuery(() => ({
  queryKey: ['setting', settingKey],
  queryFn: ({ signal }) => admin.settings.get(settingKey, signal),
}))

function overridden(value: unknown): boolean {
  return isPlainObject(value) && value.mode === 'override'
}

const counts = $derived.by(() => {
  if (!projects.isSuccess || projects.isFetching) return
  const result = { search: 0, image: 0, audio: 0, generation: 0, speech: 0, protection: 0 }
  for (const { feature_overrides: features } of projects.data) {
    if (!isPlainObject(features)) continue
    if (overridden(features.web_search)) result.search++
    if (isPlainObject(features.media_understanding)) {
      if (overridden(features.media_understanding.image)) result.image++
      if (overridden(features.media_understanding.audio)) result.audio++
    }
    if (isPlainObject(features.media_generation)) {
      if (overridden(features.media_generation.image)) result.generation++
      if (overridden(features.media_generation.speech)) result.speech++
    }
    if (overridden(features.reversible_redaction)) result.protection++
  }
  return result
})

const defaults = $derived({
  '/web-search': { query: search, rows: [[m.feature_defaults_status(), search.data?.enabled, counts?.search]] },
  '/media-understanding': {
    query: understanding,
    rows: [
      [m.media_understanding_image_title(), understanding.data?.image.enabled, counts?.image],
      [m.media_understanding_audio_title(), understanding.data?.audio.enabled, counts?.audio],
    ],
  },
  '/media-generation': {
    query: generation,
    rows: [
      [m.media_generation_image_title(), generation.data?.config.image.enabled, counts?.generation],
      [m.media_generation_speech_title(), generation.data?.config.speech.enabled, counts?.speech],
    ],
  },
  '/reversible-redaction': {
    query: protection,
    rows: [[m.feature_defaults_status(), protection.data?.setting.value === true, counts?.protection]],
  },
} as const)
</script>

<svelte:head><title>{m.feature_defaults_title()} · Stravia</title></svelte:head>
<RoutePage variant="settings">
  <PageHeader title={m.feature_defaults_title()} />
  {#if projects.isError}
    <RequestFailure
      title={m.feature_defaults_failed()}
      message={localizeBackendErrorMessage(projects.error)}
      retry={() => projects.refetch()}
      retrying={projects.isFetching} />
  {:else if projects.isFetching}
    <Skeleton class="h-4 w-36" />
  {/if}
  {#each featureTemplates as template (template.href)}
    {@const { query, rows } = defaults[template.href]}
    <SettingsSection id={template.href.slice(1)} title={template.label()}>
      {#snippet action()}
        <Button variant="outline" size="sm" href={resolve(adminPath(template.href.slice(1)))}>
          {m.feature_defaults_configure()}
        </Button>
      {/snippet}
      {#if query.isError}
        <RequestFailure
          message={localizeBackendErrorMessage(query.error)}
          retry={() => query.refetch()}
          retrying={query.isFetching} />
      {:else if query.isPending}
        <Skeleton class="h-14 w-full" />
      {:else}
        {#each rows as [title, enabled, count] (title)}
          <SettingRow
            {title}
            layout="inline"
            description={count === undefined
              ? undefined
              : count === 0
                ? m.feature_defaults_all_inherited()
                : m.feature_defaults_count({ count })}>
            <StatusIndicator
              tone={enabled ? 'healthy' : 'neutral'}
              label={enabled ? m.common_enabled_status() : m.common_disabled_status()} />
          </SettingRow>
        {/each}
      {/if}
    </SettingsSection>
  {/each}
  <div class="empty:hidden">
    <ExtensionSlot slot="feature-defaults:sections" capabilities={capabilities.data?.capabilities ?? []} />
  </div>
</RoutePage>
