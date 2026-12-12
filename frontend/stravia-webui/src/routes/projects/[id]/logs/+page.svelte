<script lang="ts">
import { getProjectWorkspace } from '#lib/project-workspace.js'
import Logs from '#lib/components/logs-workspace.svelte'

const project = getProjectWorkspace()
</script>

{#key project().id}
  <Logs projectId={project().id} />
{/key}
