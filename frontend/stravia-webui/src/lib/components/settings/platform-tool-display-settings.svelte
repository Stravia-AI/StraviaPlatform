<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { createSettingWrite } from './setting-write.js'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

type PlatformToolDisplayMode = 'auto' | 'off'

const SETTING_KEY = 'platform_tool_display'
const queryKey = ['setting', SETTING_KEY] as const
const saveDisplay = createSettingWrite(queryKey, async (next: PlatformToolDisplayMode) => {
  return admin.settings.set(displayQuery.data!.revision, { key: SETTING_KEY, value: next })
})
const displayQuery = createQuery(() => ({ queryKey, queryFn: ({ signal }) => admin.settings.get(SETTING_KEY, signal) }))

let saving = $state(false)
let saveError = $state('')
let failedMode = $state<PlatformToolDisplayMode | null>(null)

const currentMode = $derived<PlatformToolDisplayMode | undefined>(
  displayQuery.data === undefined ? undefined : displayQuery.data.setting.value === 'off' ? 'off' : 'auto',
)

const modeOptions = $derived<readonly SegmentedControlOption<PlatformToolDisplayMode>[]>([
  { value: 'auto', label: m.settings_platform_tool_display_auto() },
  { value: 'off', label: m.settings_platform_tool_display_off() },
])

async function handleValueChange(next: PlatformToolDisplayMode): Promise<void> {
  if (saving || next === currentMode) return
  saving = true
  saveError = ''
  failedMode = null
  try {
    await saveDisplay(next)
  } catch (error) {
    saveError = localizeBackendErrorMessage(error)
    failedMode = next
  } finally {
    saving = false
  }
}
</script>

<SettingsSection id="platform-tool-display" title={m.settings_platform_tool_display()}>
  {#if displayQuery.error}
    <div class="p-4">
      <RequestFailure
        title={m.settings_some_settings_not_loaded()}
        message={localizeBackendErrorMessage(displayQuery.error)}
        retry={() => void displayQuery.refetch()}
        retrying={displayQuery.isFetching} />
    </div>
  {:else if currentMode !== undefined}
    <SettingRow
      title={m.settings_platform_tool_display_mode_label()}
      hint={m.settings_platform_tool_display_description()}>
      <div class="inline-flex items-center gap-2">
        {#if saving}
          <Spinner class="size-3.5 text-muted-foreground" />
        {/if}
        <SegmentedControl
          id="platform-tool-display-mode"
          options={modeOptions}
          value={currentMode}
          disabled={saving}
          busy={saving}
          onValueChange={(value: PlatformToolDisplayMode) => void handleValueChange(value)}
          ariaLabel={m.settings_platform_tool_display_mode_label()} />
      </div>
    </SettingRow>
    {#if saveError}
      <div class="border-t border-border/60 p-4">
        <RequestFailure
          title={m.settings_platform_tool_display_save_failed()}
          message={saveError}
          retry={() => {
            if (failedMode) void handleValueChange(failedMode)
          }}
          retrying={saving} />
      </div>
    {/if}
  {:else}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {/if}
</SettingsSection>
