<script lang="ts">
import SearchIcon from '@lucide/svelte/icons/search'
import * as m from '#lib/paraglide/messages.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import type { ResourceSearch } from '#lib/resource-search.svelte.js'
let { search }: { search: ResourceSearch } = $props()
</script>

<Empty.Root class="py-10" role="status">
  <Empty.Header>
    <Empty.Media variant="icon"><SearchIcon /></Empty.Media>
    <Empty.Title>{m.resource_no_match()}</Empty.Title>
    <Empty.Description>{m.resource_try_shorter()}</Empty.Description>
  </Empty.Header>
  <Empty.Content><Button variant="outline" onclick={search.clear}>{m.resource_clear()}</Button></Empty.Content>
</Empty.Root>
