<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { MediaGenerationConfig, MediaGenerationConfigView } from '#lib/types.js'
import MediaGenerationSection from '#lib/components/media-generation-section.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const queryClient = useQueryClient()

const configQuery = createQuery(() => ({
  queryKey: ['media-generation-config'],
  queryFn: admin.mediaGeneration.config.get,
}))

// 串行提交完整配置，避免图像与语音两个区段同时操作时以过期快照互相覆盖。
let writeChain: Promise<unknown> = Promise.resolve()

function commitConfig(
  buildNext: (current: MediaGenerationConfig) => MediaGenerationConfig,
): Promise<MediaGenerationConfigView> {
  const task = writeChain.then(async () => {
    const latest = queryClient.getQueryData<MediaGenerationConfigView>(['media-generation-config']) ?? configQuery.data
    if (!latest) throw new Error(m.media_generation_settings_not_loaded())
    const view = await admin.mediaGeneration.config.update(buildNext(latest.config))
    queryClient.setQueryData(['media-generation-config'], view)
    return view
  })
  writeChain = task.catch(() => undefined)
  return task
}
</script>

<svelte:head><title>{m.media_generation_title()} · Stravia</title></svelte:head>

<RoutePage variant="settings">
  <PageHeader title={m.media_generation_title()} />

  {#if configQuery.isError}
    <RequestFailure
      title={m.media_generation_settings_not_loaded()}
      message={localizeBackendErrorMessage(configQuery.error)}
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
        commit={commitConfig} />
      <MediaGenerationSection
        kind="speech"
        capability={configQuery.data.config.speech}
        validation={configQuery.data.validation.speech}
        commit={commitConfig} />
    </div>
  {/if}
</RoutePage>
