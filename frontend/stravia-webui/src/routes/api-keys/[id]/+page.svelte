<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import ApiKeyEditor from '#lib/components/api-key-editor.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const apiKeyId = $derived(page.params.id ?? '')
const apiKeysQuery = createQuery(() => ({ queryKey: ['api-keys'], queryFn: admin.apiKeys.list }))

const apiKey = $derived(apiKeysQuery.data?.find((item) => item.id === apiKeyId))

async function returnToApiKeys(): Promise<void> {
  await goto(resolve('admin/api-keys'))
}
</script>

<svelte:head><title>{apiKey ? apiKey.name.trim() || apiKey.id : m.common_api_key()} · Stravia</title></svelte:head>

{#if apiKeysQuery.isPending}
  <div class="grid min-h-72 place-items-center"><Spinner /></div>
{:else if apiKeysQuery.isError}
  <div class="route-page">
    <PageHeader title={m.common_api_key()} />
    <RequestFailure
      title={m.api_keys_api_keys_not_loaded()}
      message={localizeBackendErrorMessage(apiKeysQuery.error)}
      retry={() => apiKeysQuery.refetch()}
      retrying={apiKeysQuery.isFetching} />
    <Button href="/admin/api-keys" variant="outline">{m.api_keys_back_api_keys()}</Button>
  </div>
{:else if !apiKey}
  <div class="route-page">
    <PageHeader title={m.api_keys_api_key_not_found()} />
    <Button href="/admin/api-keys" variant="outline">{m.api_keys_back_api_keys()}</Button>
  </div>
{:else}
  {#key apiKey.id}
    <ApiKeyEditor presentation="page" {apiKey} onSaved={returnToApiKeys} />
  {/key}
{/if}
