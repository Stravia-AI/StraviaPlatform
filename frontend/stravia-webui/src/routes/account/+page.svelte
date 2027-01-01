<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import * as m from '#lib/paraglide/messages.js'
import { adminIdentityQuery, isTauri } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { hasExperimentalFeatures } from '#lib/experimental-features.js'
import { personalSettings } from '#lib/personal-settings.svelte.js'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import RequestFailure from '#lib/components/request-failure.svelte'
import AccountCredentialsSettings from '#lib/components/settings/account-credentials-settings.svelte'
import AppearanceSettings from '#lib/components/settings/appearance-settings.svelte'
import CliDeviceSettings from '#lib/components/settings/cli-device-settings.svelte'
import DesktopStartupSettings from '#lib/components/settings/desktop-startup-settings.svelte'
import ExperimentalFeaturesSettings from '#lib/components/settings/experimental-features-settings.svelte'
import SettingsSection from '@dawnroof/ui/components/settings-section'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'

const securitySlot = !isTauri && ensureBuildExtensionsRegistered().accountSecuritySlot
const auth = createQuery(() => ({ ...adminIdentityQuery, enabled: !isTauri }))
</script>

<svelte:head><title>{m.account_personal_settings()} · Stravia</title></svelte:head>

<RoutePage variant="settings">
  <PageHeader title={m.account_personal_settings()} />
  {#if personalSettings.syncError}
    <RequestFailure
      title={m.account_preferences_sync_failed()}
      message={m.account_preferences_retry()}
      retry={() => personalSettings.refresh()} />
  {/if}
  <AppearanceSettings />
  {#if !isTauri}
    {#if auth.isPending}
      <Skeleton class="h-9" aria-busy="true" />
    {:else if auth.isError}
      <RequestFailure
        title={m.account_sign_in_section()}
        message={localizeBackendErrorMessage(auth.error)}
        retry={() => auth.refetch()}
        retrying={auth.isFetching} />
    {:else if auth.data}
      {@const username = auth.data.username?.trim() ?? ''}
      {#if securitySlot}
        {#await securitySlot() then slot}
          <slot.default {username} />
        {:catch}
          <p role="alert">{m.error_reason_module_load()}</p>
        {/await}
      {:else}
        <AccountCredentialsSettings {username} />
      {/if}
    {/if}
  {/if}
  <CliDeviceSettings />
  {#if hasExperimentalFeatures()}<ExperimentalFeaturesSettings />{/if}
  {#if isTauri}
    <SettingsSection id="device" title={m.account_device_only()}>
      <DesktopStartupSettings />
    </SettingsSection>
  {/if}
</RoutePage>
