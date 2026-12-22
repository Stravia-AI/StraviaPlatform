<script lang="ts">
import type { Snippet } from 'svelte'
import { provideProjectStale, provideProjectWorkspace } from '#lib/project-workspace.js'
import type { Project } from '#lib/types.js'

let { project, stale, children }: { project: Project; stale: boolean; children: Snippet } = $props()
provideProjectWorkspace(() => project)
provideProjectStale(() => stale)
</script>

{@render children()}
