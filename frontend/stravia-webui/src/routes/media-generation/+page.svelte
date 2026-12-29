<script lang="ts">
import { snapshotWriter } from '#lib/snapshot-policy.js'
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import { localizeMediaGenerationError } from '#lib/media-generation.js'
import type { MediaGenerationConfig, MediaGenerationConfigView } from '#lib/types.js'
import MediaGenerationSection from '#lib/components/media-generation-section.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const queryClient = useQueryClient()

const configQuery = createQuery(() => ({
  queryKey: ['media-generation-config'],
  queryFn: admin.mediaGeneration.config.get,
}))

const writer = snapshotWriter(queryClient, 'media-generation-config', { detached: true })
let queue: Promise<void> = Promise.resolve()

function commitConfig(
  buildNext: (current: MediaGenerationConfig) => MediaGenerationConfig,
): Promise<MediaGenerationConfigView> {
  const next = queue.then(() =>
    writer.save('', async () => {
      const latest =
        queryClient.getQueryData<MediaGenerationConfigView>(['media-generation-config']) ?? configQuery.data
      if (!latest) throw new Error(m.media_generation_settings_not_loaded())
      return admin.mediaGeneration.config.update({ ...buildNext(latest.config), revision: latest.revision })
    }),
  )
  queue = next.then(
    () => undefined,
    () => undefined,
  )
  return next
}
</script>

<svelte:head><title>{m.media_generation_title()} · Stravia</title></svelte:head>

<RoutePage variant="settings">
  <PageHeader title={m.media_generation_title()} />

  {#if configQuery.isError && writer.failure()}
    <p role="alert">{localizeMediaGenerationError(null, writer.failure())}</p>
  {/if}
  {#if configQuery.isError}
    <RequestFailure
      title={m.media_generation_settings_not_loaded()}
      message={localizeMediaGenerationError(null, configQuery.error)}
      retry={() => configQuery.refetch()}
      retrying={configQuery.isFetching} />
  {:else if configQuery.isPending}
    <div class="flex flex-col gap-8" aria-label={m.common_settings_loading()} aria-busy="true">
      <div class="flex flex-col gap-2">
        <Skeleton class="h-7 w-28" />
        <Skeleton class="h-32 rounded-xl" />
      </div>
      <div class="flex flex-col gap-2">
        <Skeleton class="h-7 w-28" />
        <Skeleton class="h-32 rounded-xl" />
      </div>
    </div>
  {:else if configQuery.data}
    <div class="flex flex-col gap-8">
      <MediaGenerationSection
        kind="image"
        capability={configQuery.data.config.image}
        validation={configQuery.data.validation.image}
        locked={writer.verifying.size > 0}
        commit={commitConfig} />
      <MediaGenerationSection
        kind="speech"
        capability={configQuery.data.config.speech}
        validation={configQuery.data.validation.speech}
        locked={writer.verifying.size > 0}
        commit={commitConfig} />
    </div>
  {/if}
</RoutePage>
