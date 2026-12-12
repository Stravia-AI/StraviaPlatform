<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import * as m from '#lib/paraglide/messages.js'
import { getAuthState, isTauri } from '#lib/auth.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { hasExperimentalFeatures } from '#lib/experimental-features.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import AdminCredentialsSettings from '#lib/components/settings/admin-credentials-settings.svelte'
import AppearanceSettings from '#lib/components/settings/appearance-settings.svelte'
import DesktopStartupSettings from '#lib/components/settings/desktop-startup-settings.svelte'
import ExperimentalFeaturesSettings from '#lib/components/settings/experimental-features-settings.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const auth = createQuery(() => ({ queryKey: ['auth-state'], queryFn: getAuthState, enabled: !isTauri }))
</script>

<svelte:head><title>{m.account_personal_settings()} · Stravia</title></svelte:head>

<div class="route-page route-page-column">
  <PageHeader title={m.account_personal_settings()} />
  <AppearanceSettings />
  {#if !isTauri}
    {#if auth.isPending}
      <Skeleton class="h-9" aria-busy="true" />
    {:else if auth.isError}
      <RequestFailure
        title={m.settings_admin_credentials()}
        message={localizeBackendErrorMessage(auth.error)}
        retry={() => auth.refetch()}
        retrying={auth.isFetching} />
    {:else if auth.data.mode === 'server' && auth.data.authenticated}
      <AdminCredentialsSettings username={auth.data.username?.trim() ?? ''} />
    {/if}
  {/if}
  {#if isTauri || hasExperimentalFeatures()}
    <SettingsSection id="device" title={m.account_device_only()}>
      {#if isTauri}<DesktopStartupSettings />{/if}
      {#if hasExperimentalFeatures()}<ExperimentalFeaturesSettings />{/if}
    </SettingsSection>
  {/if}
</div>
