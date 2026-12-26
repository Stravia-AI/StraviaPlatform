<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { localizeMediaGenerationError } from '#lib/media-generation.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import * as Item from '#lib/components/ui/item/index.js'
import { sortLogicalModels } from '#lib/logical-model.js'
import type { EligibleMediaGenerationRoute, MediaGenerationKind } from '#lib/types.js'
import { cn } from '#lib/utils.js'

interface Props {
  kind: MediaGenerationKind
  /** 至少一个可用模型；空状态由调用方连同添加入口一起呈现。 */
  routes: EligibleMediaGenerationRoute[]
  loading: boolean
  error: unknown
  /** Allows the related enable switch to reference this single visible error. */
  errorId?: string
  retry: () => unknown
  retrying: boolean
}

let { kind, routes, loading, error, errorId, retry, retrying }: Props = $props()
const title = $derived(
  kind === 'image' ? m.media_generation_image_route_title() : m.media_generation_speech_route_title(),
)
// 与其他模型选择入口同一顺序：按展示名排序，未命名模型以模型 ID 参与排序。
const sortedRoutes = $derived(
  sortLogicalModels(routes.map((route) => ({ ...route, model_id: route.id, display_name: route.name }))),
)
</script>

{#if error}
  <div id={errorId} class="w-full min-w-0">
    <RequestFailure
      title={kind === 'image'
        ? m.media_generation_image_routes_not_loaded()
        : m.media_generation_speech_routes_not_loaded()}
      message={localizeMediaGenerationError(kind, error)}
      {retry}
      {retrying} />
  </div>
{:else if loading}
  <Skeleton class="h-11 w-full" aria-label={m.media_generation_routes_loading()} aria-busy="true" />
{:else}
  <ul class="flex w-full min-w-0 flex-col divide-y divide-border/60" aria-label={title}>
    {#each sortedRoutes as route (route.id)}
      {@const name = route.name?.trim() ?? ''}
      {@const named = Boolean(name) && name !== route.id}
      <li class="min-w-0 py-2 first:pt-0 last:pb-0">
        <Item.Root class="gap-x-4 gap-y-1 border-0 p-0">
          {#if named}
            <Item.Title>{name}</Item.Title>
          {/if}
          <!-- 未命名模型的 ID 就是主识别信息：靠左按技术值显示；有名称时靠右作为只读值。 -->
          <Item.Actions class={cn('max-w-full', named && 'ms-auto')}>
            <TechnicalValue value={route.id} wrap copyable class={named ? 'text-muted-foreground' : undefined} />
          </Item.Actions>
        </Item.Root>
      </li>
    {/each}
  </ul>
{/if}
