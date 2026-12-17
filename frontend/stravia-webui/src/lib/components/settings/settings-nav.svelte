<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'

import { tabsListVariants, tabsTriggerVariants } from '#lib/components/ui/tabs/index.js'
import { settingsGroups, settingsGroupHref, settingsGroupLabels, type SettingsGroup } from '#lib/settings-groups.js'

interface Props {
  current: SettingsGroup
}

let { current }: Props = $props()
</script>

<nav
  class={tabsListVariants({ variant: 'line', class: 'route-tabs grow' })}
  data-variant="line"
  data-orientation="horizontal"
  aria-label={m.settings_sections()}>
  {#each settingsGroups as group (group)}
    <a
      class={tabsTriggerVariants()}
      data-active={current === group ? '' : undefined}
      aria-current={current === group ? 'page' : undefined}
      data-sveltekit-keepfocus
      href={resolve(settingsGroupHref(group))}>
      {settingsGroupLabels[group]()}
    </a>
  {/each}
</nav>
