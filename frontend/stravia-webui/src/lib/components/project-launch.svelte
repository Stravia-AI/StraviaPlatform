<script lang="ts">
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import { recentProjectIds } from '#lib/project-selection.js'
import { projectPath } from '#lib/project-workspace.js'
import RequestFailure from './request-failure.svelte'

const projects = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list, staleTime: 0 }))
$effect(() => {
  if (!projects.isSuccess || projects.isFetching) return
  const last = recentProjectIds()[0]
  const items = projects.data
  const target = last ? items.find((item) => item.id === last) : items.length === 1 ? items[0] : undefined
  void goto(resolve(target ? projectPath(target.id) : last ? '/projects?unavailable' : '/projects'), { replace: true })
})
</script>

{#if projects.isError}
  <RequestFailure
    title={m.projects_list_failed()}
    message={localizeBackendErrorMessage(projects.error)}
    retry={() => projects.refetch()}
    retrying={projects.isFetching} />
{:else}
  <p role="status" class="text-sm text-muted-foreground">{m.common_loading()}</p>
{/if}
