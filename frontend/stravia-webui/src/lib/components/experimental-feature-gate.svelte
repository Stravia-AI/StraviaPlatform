<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import type { Snippet } from 'svelte'
import { getExperimentalFeature, type ExperimentalFeatureId } from '#lib/experimental-features.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { settingsGroupHref } from '#lib/settings-groups.js'
import PageHeader from '#lib/components/page-header.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'

interface Props {
  feature: ExperimentalFeatureId
  children: Snippet
}

let { feature, children }: Props = $props()

const enabled = $derived(experimentalFeatures.isEnabled(feature))
const featureLabel = $derived(getExperimentalFeature(feature)?.label() ?? feature)
</script>

<svelte:head>
  {#if !enabled}<title>{featureLabel} · Stravia</title>{/if}
</svelte:head>

{#if enabled}
  {@render children()}
{:else}
  <div class="route-page route-page-empty" data-slot="experimental-feature-gate" data-feature={feature}>
    <PageHeader title={featureLabel} />

    <Empty.Root class="mx-auto my-auto w-full max-w-xl py-10">
      <Empty.Header>
        <Empty.Title>{m.experimental_feature_gate_title()}</Empty.Title>
        <Empty.Description>
          {m.experimental_feature_gate_description({ feature: featureLabel })}
        </Empty.Description>
      </Empty.Header>
      <Empty.Content>
        <Button href={resolve(settingsGroupHref('advanced', 'experimental-features'))}>
          {m.experimental_feature_gate_open_settings()}
        </Button>
      </Empty.Content>
    </Empty.Root>
  </div>
{/if}
