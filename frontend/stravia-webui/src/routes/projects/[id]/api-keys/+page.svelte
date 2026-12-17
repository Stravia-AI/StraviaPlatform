<script lang="ts">
import { page } from '$app/state'
import ApiKeyList from '#lib/components/api-key-list.svelte'
import { getProjectWorkspace } from '#lib/project-workspace.js'

const currentProject = getProjectWorkspace()
</script>

<ApiKeyList
  editKeyId={page.url.searchParams.get('edit')}
  project={currentProject()}
  focusHistoryRecall={page.url.searchParams.get('focus') === 'history-recall'} />
