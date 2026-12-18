<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import { onMount } from 'svelte'
import { on } from 'svelte/events'
import { toast } from 'svelte-sonner'
import { adminRequest } from '#lib/admin-client.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'

interface Device {
  id: string
  default_project_id: string
  issued_at: number | null
  last_used_at: number | null
}

const devices = createQuery(() => ({
  queryKey: ['cli-devices'],
  refetchOnWindowFocus: 'always',
  queryFn: ({ signal }) => adminRequest<Device[]>('GET', '/cli/devices', undefined, true, signal),
  gcTime: 0,
}))
let revoking = $state(false)

// 桌面批准时终端尚未换取凭据，保留手动刷新入口，不能把批准当成登录完成。
let approvedHere = $state(false)
onMount(() =>
  on(window, 'stravia-cli-approved', () => {
    approvedHere = true
  }),
)

async function revoke(id: string): Promise<void> {
  revoking = true
  try {
    await adminRequest<void>('DELETE', `/cli/devices/${encodeURIComponent(id)}`)
    await devices.refetch()
  } catch {
    toast.error(m.cli_revoke_failed())
  } finally {
    revoking = false
  }
}
</script>

{#if experimentalFeatures.isEnabled('stravia-cli') || approvedHere || devices.data?.length || devices.isError}
  <SettingsSection id="cli-devices" title={m.cli_devices()}>
    {#snippet action()}
      <Button variant="outline" size="sm" disabled={devices.isFetching || revoking} onclick={() => devices.refetch()}>
        {m.common_refresh()}
      </Button>
    {/snippet}
    {#if devices.isPending}
      <Skeleton class="h-9" aria-busy="true" />
    {:else if devices.isError}
      <RequestFailure message={m.cli_devices_failed()} />
    {:else}
      {#each devices.data as device (device.id)}
        {@const label = device.id.slice(0, 10)}
        <SettingRow
          title={m.cli_device_label({ id: label, project: device.default_project_id })}
          description={device.issued_at !== null && device.last_used_at !== null
            ? m.cli_device_times({
                login: formatLogTime(device.issued_at * 1000, localeState.current),
                activity: formatLogTime(device.last_used_at * 1000, localeState.current),
              })
            : m.cli_device_legacy()}>
          <AlertDialog.Root>
            <AlertDialog.Trigger
              class={buttonVariants({ variant: 'outline', size: 'sm' })}
              disabled={revoking}
              aria-label={m.cli_revoke_label({ id: label })}>
              {m.cli_revoke()}
            </AlertDialog.Trigger>
            <AlertDialog.Content>
              <AlertDialog.Header>
                <AlertDialog.Title>{m.cli_revoke_label({ id: label })}</AlertDialog.Title>
                <AlertDialog.Description>{m.cli_revoke_impact()}</AlertDialog.Description>
              </AlertDialog.Header>
              <AlertDialog.Footer>
                <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
                <AlertDialog.Action variant="destructive" disabled={revoking} onclick={() => revoke(device.id)}>
                  {m.cli_revoke()}
                </AlertDialog.Action>
              </AlertDialog.Footer>
            </AlertDialog.Content>
          </AlertDialog.Root>
        </SettingRow>
      {:else}
        <Empty.Root>
          <Empty.Header><Empty.Description>{m.cli_devices_empty()}</Empty.Description></Empty.Header>
        </Empty.Root>
      {/each}
    {/if}
  </SettingsSection>
{/if}
