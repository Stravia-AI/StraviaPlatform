<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { EXPERIMENTAL_FEATURE_CATALOG } from '#lib/experimental-features.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { personalSettings } from '#lib/personal-settings.svelte.js'
import { formatList } from '#lib/format.js'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import { Switch } from '#lib/components/ui/switch/index.js'

const includedFeatures = $derived(formatList(EXPERIMENTAL_FEATURE_CATALOG.map((feature) => feature.label())))
</script>

<SettingsSection id="experimental-features" title={m.settings_experimental_features()}>
  <SettingRow
    layout="inline"
    title={m.settings_experimental_features_toggle()}
    labelFor="experimental-features-enabled"
    description={m.settings_experimental_features_description({ features: includedFeatures })}
    hint={m.settings_experimental_features_hint()}>
    {#snippet children({ descriptionId })}
      <Switch
        id="experimental-features-enabled"
        aria-describedby={descriptionId}
        bind:checked={
          () => experimentalFeatures.enabled, (next: boolean) => personalSettings.change('experimental', next)
        } />
    {/snippet}
  </SettingRow>
</SettingsSection>
