<script lang="ts">
import { page } from '$app/state'
import ApiKeyList from '#lib/components/api-key-list.svelte'

const filterProjectId = $derived(page.url.searchParams.get('project_id') || undefined)
</script>

{#key filterProjectId}
  <ApiKeyList {filterProjectId} />
{/key}
