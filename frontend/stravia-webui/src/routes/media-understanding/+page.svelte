<script lang="ts">
import { snapshotWriter } from '#lib/snapshot-policy.js'
import * as m from '#lib/paraglide/messages.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import AudioUnderstandingSection from '#lib/components/audio-understanding-section.svelte'
import MediaUnderstandingSection from '#lib/components/media-understanding-section.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const writer = snapshotWriter(useQueryClient(), 'media-understanding-config', { detached: true })
const configQuery = createQuery(() => ({
  queryKey: ['media-understanding-config'],
  queryFn: admin.mediaUnderstanding.get,
}))
</script>

<svelte:head><title>{m.media_understanding_title()} · Stravia</title></svelte:head>

<RoutePage variant="settings">
  <PageHeader title={m.media_understanding_title()} />

  {#if configQuery.isError && writer.failure()}
    <p role="alert">{localizeBackendErrorMessage(writer.failure())}</p>
  {/if}
  {#if configQuery.isError}
    <RequestFailure
      title={m.media_understanding_settings_not_loaded()}
      message={localizeBackendErrorMessage(configQuery.error)}
      retry={() => configQuery.refetch()}
      retrying={configQuery.isFetching} />
  {/if}
  {#if configQuery.isPending}
    <div class="flex flex-col gap-4" aria-label={m.common_settings_loading()} aria-busy="true">
      <Skeleton class="h-12" />
      <Skeleton class="h-12" />
    </div>
  {:else if configQuery.data}
    <div class="flex flex-col gap-8">
      <MediaUnderstandingSection kind="image" config={configQuery.data.image} />
      <AudioUnderstandingSection config={configQuery.data.audio} />
    </div>
  {/if}
</RoutePage>
