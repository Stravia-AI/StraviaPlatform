<script lang="ts">
import type { Snippet } from 'svelte'
import * as m from '#lib/paraglide/messages.js'
import type { FeatureOverrideMode } from '#lib/types.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  title: string
  showTitle?: boolean
  view: { effective: { enabled: boolean }; global_enabled?: boolean }
  available?: boolean
  mode: FeatureOverrideMode
  enabled: boolean
  dirty: boolean
  saving: boolean
  save: () => Promise<void>
  cancel: () => void
  children?: Snippet
}

let {
  title,
  showTitle = false,
  view,
  available = true,
  mode = $bindable(),
  enabled = $bindable(),
  dirty,
  saving,
  save,
  cancel,
  children,
}: Props = $props()
const id = $props.id()
const active = $derived(mode === 'override' ? enabled : (view.global_enabled ?? view.effective.enabled))
</script>

<section aria-labelledby={id} class="min-w-0">
  <h2 {id} class={showTitle ? 'route-section-title mb-2' : 'sr-only'}>{title}</h2>
  <fieldset disabled={saving} class="min-w-0">
    <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-y py-3">
      <SegmentedControl
        ariaLabelledby={id}
        value={mode}
        options={[
          { value: 'inherit', label: m.projects_features_mode_inherit() },
          { value: 'override', label: m.projects_features_mode_override() },
        ]}
        onValueChange={(next: FeatureOverrideMode) => (mode = next)}
        disabled={saving} />
      <div class="ms-auto flex items-center gap-3">
        <StatusIndicator
          compact
          label={active ? m.common_enabled_status() : m.common_disabled_status()}
          tone={active && available ? 'healthy' : 'neutral'} />
        {#if mode === 'override'}
          <Switch bind:checked={enabled} aria-labelledby={id} disabled={saving} />
        {/if}
      </div>
    </div>
    {@render children?.()}
  </fieldset>
  {#if dirty || saving}
    <div class="sticky bottom-0 z-10 flex flex-wrap items-center justify-end gap-2 bg-background py-3">
      <span class="me-auto text-xs text-muted-foreground">{m.projects_features_unsaved()}</span>
      <Button variant="outline" disabled={saving} onclick={cancel}>{m.common_cancel()}</Button>
      <Button disabled={saving} onclick={save}>
        {#if saving}<Spinner />{/if}{m.common_save()}
      </Button>
    </div>
  {/if}
</section>
