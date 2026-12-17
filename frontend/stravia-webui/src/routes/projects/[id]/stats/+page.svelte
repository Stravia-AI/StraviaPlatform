<script lang="ts">
import { getProjectWorkspace } from '#lib/project-workspace.js'
import Usage from '#lib/components/stats-workspace.svelte'

const project = getProjectWorkspace()
</script>

<Usage projectId={project().id} />
