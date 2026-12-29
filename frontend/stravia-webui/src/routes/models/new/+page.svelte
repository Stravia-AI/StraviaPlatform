<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { page } from '$app/state'
import { createQuery } from '@tanstack/svelte-query'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import ModelEditor from '#lib/components/model-editor.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const providersQuery = createQuery(() => ({ queryKey: ['providers'], queryFn: admin.providers.list }))
const initialProviderId = $derived(page.url.searchParams.get('provider') ?? '')
const initialModelId = $derived(page.url.searchParams.get('model') ?? '')
</script>

<svelte:head><title>{m.common_add_model()} · Stravia</title></svelte:head>

{#if providersQuery.isPending}
  <RoutePage variant="settings">
    <div class="grid min-h-72 place-items-center"><Spinner /></div>
  </RoutePage>
{:else if providersQuery.isError}
  <RoutePage variant="settings">
    <PageHeader title={m.common_add_model()} />
    <RequestFailure
      title={m.providers_model_services_not_loaded()}
      message={localizeBackendErrorMessage(providersQuery.error)}
      retry={() => providersQuery.refetch()}
      retrying={providersQuery.isFetching} />
    <Button href="/admin/models" variant="outline">{m.models_back_models()}</Button>
  </RoutePage>
{:else}
  <ModelEditor providers={providersQuery.data ?? []} {initialProviderId} {initialModelId} />
{/if}
