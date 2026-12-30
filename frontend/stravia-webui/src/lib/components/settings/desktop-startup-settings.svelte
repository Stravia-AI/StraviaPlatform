<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { createSettingWrite } from './setting-write.js'

import TechnicalDetails from '#lib/components/technical-details.svelte'
import {
  localizeDesktopSettingsError,
  getDesktopClientSettings,
  setDesktopLaunchAtLogin,
  setDesktopSilentStart,
} from '#lib/desktop-client.js'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '@dawnroof/ui/components/settings-section'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

const queryKey = ['desktop-client-settings'] as const
const clientQuery = createQuery(() => ({ queryKey, queryFn: getDesktopClientSettings }))
const clientState = $derived(clientQuery.data)
const commands = { launchAtLogin: setDesktopLaunchAtLogin, silentStart: setDesktopSilentStart }
type Preference = keyof typeof commands
const saveStartup = createSettingWrite(queryKey, ({ key, enabled }: { key: Preference; enabled: boolean }) =>
  commands[key](enabled),
)
const errors = $state<Partial<Record<Preference, ReturnType<typeof localizeDesktopSettingsError>>>>({})
let pending = $state<Preference>()

async function applyStartupToggle(key: Preference, enabled: boolean): Promise<void> {
  // 静默启动依赖开机启动的已保存状态，提交期间不能切换另一项。
  if (pending) return
  pending = key
  errors[key] = undefined
  try {
    await saveStartup({ key, enabled })
  } catch (error) {
    errors[key] = localizeDesktopSettingsError(error, 'startup')
  } finally {
    pending = undefined
  }
}
</script>

{#snippet startupError(key: Preference)}
  {#if errors[key]}
    <Field.Error id={`startup-${key}-error`} class="px-4 pb-3">
      {errors[key].summary}
      <TechnicalDetails summary={errors[key].summary} detail={errors[key].rawDetail} />
    </Field.Error>
  {/if}
{/snippet}

<SettingsSection id="startup" title={m.settings_startup()}>
  {#if clientState}
    <SettingRow title={m.desktop_client_launch_at_login()} labelFor="desktop-launch-at-login" layout="inline">
      {#if pending === 'launchAtLogin'}<Spinner aria-label={m.settings_saving()} />{/if}
      <Switch
        id="desktop-launch-at-login"
        bind:checked={
          () => clientState.launchAtLogin, (enabled: boolean) => void applyStartupToggle('launchAtLogin', enabled)
        }
        aria-describedby={errors.launchAtLogin ? 'startup-launchAtLogin-error' : undefined}
        disabled={!!pending} />
    </SettingRow>
    {@render startupError('launchAtLogin')}
    {#if clientState.launchAtLogin}
      <SettingRow
        nested
        layout="inline"
        title={m.desktop_client_silent_start()}
        labelFor="desktop-silent-start"
        hint={m.desktop_client_silent_start_hint()}>
        {#if pending === 'silentStart'}<Spinner aria-label={m.settings_saving()} />{/if}
        <Switch
          id="desktop-silent-start"
          bind:checked={
            () => clientState.silentStart, (enabled: boolean) => void applyStartupToggle('silentStart', enabled)
          }
          aria-describedby={errors.silentStart ? 'startup-silentStart-error' : undefined}
          disabled={!!pending} />
      </SettingRow>
      {@render startupError('silentStart')}
    {/if}
  {:else if clientQuery.isError}
    <div class="flex flex-wrap items-center gap-3 px-4 py-3 text-sm text-muted-foreground">
      <p>{m.desktop_client_settings_unavailable()}</p>
      <Button variant="outline" size="sm" onclick={() => void clientQuery.refetch()}>{m.common_retry()}</Button>
    </div>
  {:else}
    <p role="status" class="flex items-center gap-2 px-4 py-3 text-sm text-muted-foreground">
      <Spinner />{m.desktop_client_loading()}
    </p>
  {/if}
</SettingsSection>
