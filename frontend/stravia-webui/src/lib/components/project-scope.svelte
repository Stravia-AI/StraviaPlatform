<script lang="ts">
import type { Snippet } from 'svelte'
import { provideProjectWorkspace } from '#lib/project-workspace.js'
import type { Project } from '#lib/types.js'

let { project, children }: { project: Project; children: Snippet } = $props()
provideProjectWorkspace(() => project)
</script>

{@render children()}
