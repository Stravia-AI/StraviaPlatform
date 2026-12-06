<script lang="ts">
import type { Snippet } from 'svelte'
import ExperimentalFeatureGate from '#lib/components/experimental-feature-gate.svelte'

let { children }: { children: Snippet } = $props()
</script>

<ExperimentalFeatureGate feature="workers">
  {@render children()}
</ExperimentalFeatureGate>
