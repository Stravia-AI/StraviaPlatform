<script lang="ts">
import type { Snippet } from 'svelte'
import * as m from '#lib/paraglide/messages.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import type { FeatureOverrideMode } from '#lib/types.js'
import EditorActions from '@dawnroof/ui/components/editor-actions'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Button } from '#lib/components/ui/button/index.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  title: string
  showTitle?: boolean
  inheritLabel?: string
  view: { effective: { enabled: boolean }; global_enabled?: boolean }
  available?: boolean
  mode: FeatureOverrideMode
  enabled: boolean
  dirty: boolean
  saving: boolean
  error?: string
  save: () => Promise<void>
  cancel: () => void
  children?: Snippet
}

let {
  title,
  showTitle = false,
  inheritLabel,
  view,
  available = true,
  mode = $bindable(),
  enabled = $bindable(),
  dirty,
  saving,
  error,
  save,
  cancel,
  children,
}: Props = $props()
const id = $props.id()
const active = $derived(mode === 'override' ? enabled : (view.global_enabled ?? view.effective.enabled))
</script>

<section aria-labelledby={id} class="min-w-0">
  <h2 {id} class={showTitle ? 'route-section-title' : 'sr-only'}>{title}</h2>
  <fieldset disabled={saving} class="min-w-0">
    <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-y py-3">
      <SegmentedControl
        ariaLabelledby={id}
        value={mode}
        options={[
          { value: 'inherit', label: inheritLabel ?? m.projects_features_mode_inherit() },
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
  {#if dirty && error}<Alert.Root variant="destructive" role="alert">
      <Alert.Description>{error}</Alert.Description>
    </Alert.Root>{/if}
  {#if dirty || saving}
    <EditorActions>
      <span class="me-auto text-xs text-muted-foreground">{m.projects_features_unsaved()}</span>
      <Button variant="outline" disabled={saving} onclick={cancel}>{m.common_cancel()}</Button>
      <Button disabled={saving} aria-busy={saving} onclick={save}>
        {#if saving}<Spinner data-icon="inline-start" aria-hidden="true" />{/if}{m.common_save()}
      </Button>
    </EditorActions>
  {/if}
</section>
