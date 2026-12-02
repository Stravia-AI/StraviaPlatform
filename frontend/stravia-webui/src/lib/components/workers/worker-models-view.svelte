<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import type { WorkerDetailView } from '#lib/types/worker.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

interface Props {
  worker: WorkerDetailView
}

let { worker }: Props = $props()

const modelsQuery = createQuery(() => ({
  queryKey: ['worker-models', worker.id],
  queryFn: () => admin.workers.listModels(worker.id),
}))

const models = $derived(modelsQuery.data ?? [])
const readyCount = $derived(models.filter((item) => item.install_state === 'ready').length)
</script>

<!--
  Dedicated `?view=models` workspace mount point for `/workers/[id]`.
  Ticket 16 replaces/expands this component into the full 3-tab Installed / Discover / Downloads workspace
  without modifying `/workers/[id]/+page.svelte`.
-->
<section class="route-section" data-slot="worker-models-view" aria-labelledby="worker-models-heading">
  <div class="route-section-header">
    <div class="flex flex-wrap items-center gap-2.5">
      <h2 id="worker-models-heading" class="route-section-title">{m.workers_tab_models()}</h2>
      {#if !modelsQuery.isPending && !modelsQuery.isError}
        <Badge variant="secondary" class="font-technical tabular-nums">
          {m.workers_models_installed_summary({ ready: readyCount, total: models.length })}
        </Badge>
      {/if}
    </div>
  </div>

  {#if modelsQuery.isPending}
    <div class="flex flex-col border-y" aria-label={m.model_editor_loading_worker_models()}>
      {#each Array(3) as _, index (index)}
        <div class="grid grid-cols-[2fr_1fr_1fr_1fr] gap-4 border-b p-3 last:border-b-0">
          <Skeleton class="h-5" /><Skeleton class="h-5" /><Skeleton class="h-5" /><Skeleton class="h-5" />
        </div>
      {/each}
    </div>
  {:else if modelsQuery.isError}
    <RequestFailure
      title={m.workers_models_load_failed()}
      message={localizeBackendErrorMessage(modelsQuery.error)}
      retry={() => modelsQuery.refetch()}
      retrying={modelsQuery.isFetching} />
  {:else if models.length === 0}
    <div class="flex flex-col items-center gap-2 rounded-xl border border-dashed px-4 py-10 text-center">
      <p class="text-sm font-medium text-foreground">{m.workers_models_empty_title()}</p>
      <p class="max-w-md text-xs text-muted-foreground">{m.workers_models_empty_description()}</p>
    </div>
  {:else}
    {@const columns = '@min-[44rem]/worker-models:grid-cols-[minmax(12rem,2fr)_8rem_8rem_7rem_5rem]'}
    <div role="table" aria-label={m.workers_tab_models()} class="@container/worker-models border-y">
      <div
        role="row"
        class={[
          'hidden gap-x-6 border-b py-2 text-xs font-medium text-muted-foreground @min-[44rem]/worker-models:grid',
          columns,
        ]}>
        <div role="columnheader">{m.model_editor_worker_model_label()}</div>
        <div role="columnheader">{m.common_status()}</div>
        <div role="columnheader">{m.workers_models_col_residency()}</div>
        <div role="columnheader" class="text-right">{m.workers_models_col_disk()}</div>
        <div role="columnheader" class="text-right">{m.workers_column_routes()}</div>
      </div>
      {#each models as item (`${item.engine_id}:${item.model_id}`)}
        <div
          role="row"
          class={[
            'grid gap-x-6 gap-y-2 py-3 not-first:border-t @min-[44rem]/worker-models:items-center',
            columns,
          ]}>
          <div role="cell" class="min-w-0">
            <div class="flex flex-wrap items-center gap-2">
              <span class="font-medium break-words">{item.display_name?.trim() || item.model_id}</span>
              <Badge variant="outline" class="font-technical text-[11px]">{item.engine_id}</Badge>
              {#if item.license_badge?.license_id}
                <Badge variant="secondary" class="font-technical text-[11px]">
                  {item.license_badge.license_id}
                </Badge>
              {/if}
            </div>
            {#if item.display_name?.trim() && item.display_name.trim() !== item.model_id}
              <TechnicalValue value={item.model_id} class="mt-0.5 text-muted-foreground" />
            {/if}
          </div>
          <div role="cell">
            <StatusIndicator
              compact
              tone={item.install_state === 'ready' ? 'healthy' : 'warning'}
              label={item.install_state === 'ready'
                ? m.model_editor_worker_model_ready()
                : m.model_editor_worker_model_unavailable()} />
          </div>
          <div role="cell">
            <Badge variant={item.vram_state === 'loaded' ? 'default' : 'outline'} class="text-[11px]">
              {item.vram_state === 'loaded'
                ? m.model_editor_worker_vram_loaded()
                : m.model_editor_worker_vram_idle()}
            </Badge>
          </div>
          <div role="cell" class="font-technical text-xs text-muted-foreground tabular-nums @min-[44rem]/worker-models:text-right">
            {formatBytes(item.disk_bytes)}
          </div>
          <div role="cell" class="font-technical text-xs tabular-nums @min-[44rem]/worker-models:text-right">
            {item.route_count}
          </div>
        </div>
      {/each}
    </div>
  {/if}
</section>
