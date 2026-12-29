<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { page } from '$app/state'
import { createQuery, useIsMutating } from '@tanstack/svelte-query'

import { admin, routeListWriteKey } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName } from '#lib/logical-model.js'
import ModelEditor from '#lib/components/model-editor.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const routeId = $derived(page.params.id ?? '')
const pendingWrites = useIsMutating({
  mutationKey: routeListWriteKey,
  predicate: ({ state: { variables } }) =>
    typeof variables === 'object' && variables !== null && 'id' in variables && variables.id === routeId,
})
const providersQuery = createQuery(() => ({ queryKey: ['providers'], queryFn: admin.providers.list }))
const routeQuery = createQuery(() => ({
  queryKey: ['models', routeId],
  queryFn: ({ signal, queryKey }) => admin.models.get(queryKey[1], signal),
  enabled: Boolean(routeId) && !pendingWrites.current,
  // 编辑器只在初始化时复制草稿；重新打开时必须等本次读取，不能沿用缓存。
  staleTime: 0,
}))
// 两个查询都要先订阅；同值回读会复用 data，不能靠数据变化唤醒编辑器。
const resourceStatus = $derived.by(() => {
  const providerStatus = providersQuery.status
  const routeStatus = routeQuery.status
  const fetched = routeQuery.isFetchedAfterMount
  const writing = pendingWrites.current
  if (writing || providerStatus === 'pending' || routeStatus === 'pending' || !fetched) return 'pending'
  if (providerStatus === 'error' || routeStatus === 'error') return 'error'
  return 'ready'
})
const model = $derived(routeQuery.data)
</script>

<svelte:head><title>{model ? effectiveModelDisplayName(model) : m.common_model()} · Stravia</title></svelte:head>

{#if resourceStatus === 'pending'}
  <RoutePage variant="settings">
    <div class="grid min-h-72 place-items-center"><Spinner /></div>
  </RoutePage>
{:else if resourceStatus === 'error'}
  <RoutePage variant="settings">
    <PageHeader title={m.common_model()} />
    <RequestFailure
      title={m.models_models_not_loaded()}
      message={localizeBackendErrorMessage(providersQuery.error ?? routeQuery.error)}
      retry={() => Promise.all([providersQuery.refetch(), routeQuery.refetch()])}
      retrying={providersQuery.isFetching || routeQuery.isFetching} />
    <Button href="/admin/models" variant="outline">{m.models_back_models()}</Button>
  </RoutePage>
{:else if !model}
  <RoutePage variant="settings">
    <PageHeader title={m.models_model_not_found()} />
    <Button href="/admin/models" variant="outline">{m.models_back_models()}</Button>
  </RoutePage>
{:else}
  {#key model.id}
    <ModelEditor {model} providers={providersQuery.data ?? []} />
  {/key}
{/if}
