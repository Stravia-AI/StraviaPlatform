<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import CircleAlertIcon from '@lucide/svelte/icons/circle-alert'
import type { PluginSummary } from '#lib/types.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'

interface Props {
  open: boolean
  target: PluginSummary | undefined
  uninstalling: boolean
  error: string | undefined
  locked: (vendorId: string) => boolean
  onOpenChange: (open: boolean) => void
  onConfirm: () => void
}

let { open, target, uninstalling, error, locked, onOpenChange, onConfirm }: Props = $props()
</script>

<AlertDialog.Root bind:open={() => open, onOpenChange} pending={uninstalling}>
  {#if target}
    <AlertDialog.Content class="max-h-[calc(100svh-2rem)] overflow-y-auto sm:max-w-lg">
      <AlertDialog.Header>
        <AlertDialog.Title>
          {m.vendor_plugins_uninstall_title({ name: target.name })}
        </AlertDialog.Title>
        <AlertDialog.Description>{m.vendor_plugins_uninstall_description()}</AlertDialog.Description>
      </AlertDialog.Header>

      <div class="flex flex-col gap-3">
        <Alert.Root>
          <Alert.Title>{m.vendor_plugins_uninstall_retained_title()}</Alert.Title>
          <Alert.Description>{m.vendor_plugins_uninstall_retained_description()}</Alert.Description>
        </Alert.Root>
        <Alert.Root variant="warning">
          <CircleAlertIcon />
          <Alert.Title>{m.vendor_plugins_uninstall_interruptions_title()}</Alert.Title>
          <Alert.Description>{m.vendor_plugins_uninstall_interruptions_description()}</Alert.Description>
        </Alert.Root>
        {#if error}
          <RequestFailure title={m.vendor_plugins_uninstall_failed()} message={error} />
        {/if}
      </div>

      <AlertDialog.Footer>
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" disabled={locked(target.vendor_id)} onclick={onConfirm}>
          {uninstalling ? m.vendor_plugins_uninstalling() : m.vendor_plugins_uninstall_confirm()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  {/if}
</AlertDialog.Root>
