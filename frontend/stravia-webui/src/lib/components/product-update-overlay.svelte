<script lang="ts">
import { browser } from '$app/env'
import * as m from '#lib/paraglide/messages.js'
import DownloadIcon from '@lucide/svelte/icons/download'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import { createQuery } from '@tanstack/svelte-query'
import { onDestroy, untrack } from 'svelte'
import { toast } from 'svelte-sonner'
import { productUpdateNotesQueryOptions } from '#lib/admin-client.js'
import ProductUpdateNotesBody from '#lib/components/product-update-notes-body.svelte'
import UpdateNotification from '#lib/components/update-notification.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import { INTERACTIVE_TOAST_OPTIONS } from '#lib/components/ui/sonner/options.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { openExternalUrl } from '#lib/open-external.js'
import { supportsInAppInstallProgress } from '#lib/product-update.js'
import { getProductUpdateCoordinator } from '#lib/product-update.svelte.js'

const updates = getProductUpdateCoordinator()
const currentChannel = $derived(updates.status?.channel ?? 'release')
const showInstallingOverlay = $derived(
  updates.state.phase === 'installing' && supportsInAppInstallProgress(browser ? navigator.userAgent : ''),
)
const notesDialogQuery = createQuery(() =>
  productUpdateNotesQueryOptions(currentChannel, updates.notesDialog?.version, Boolean(updates.notesDialog)),
)
const notesDialogReleaseUrl = $derived(
  updates.notesDialog?.releaseUrl ?? notesDialogQuery.data?.entries[0]?.release_url ?? null,
)
const canDownloadFromNotesDialog = $derived(
  Boolean(
    updates.notesDialog &&
    updates.notesDialog.version === updates.status?.available_update?.version &&
    updates.status?.download_supported &&
    updates.status?.available_update?.download_available &&
    updates.state.phase === 'available',
  ),
)
const notificationId = 'product-update-available'

// Sonner 只承接展示，关闭通知与跳过版本的规则仍由更新协调器持有。
$effect(() => {
  const update = updates.notification
  const downloadSupported = updates.status?.download_supported ?? false
  untrack(() => {
    if (!update) {
      toast.dismiss(notificationId)
      return
    }
    const dismiss = () => {
      if (updates.notification?.version === update.version) updates.dismissNotification()
    }
    toast.custom(UpdateNotification, {
      ...INTERACTIVE_TOAST_OPTIONS,
      id: notificationId,
      duration: Number.POSITIVE_INFINITY,
      onDismiss: dismiss,
      componentProps: {
        update,
        downloadSupported,
        onDismiss: dismiss,
        onDownload: () => void updates.downloadAvailableUpdate(),
        onViewNotes: () => updates.openNotesDialog(update.version, update.release_url),
        onSkip: () => void updates.skipAvailableVersion(),
      },
    })
  })
})

onDestroy(() => toast.dismiss(notificationId))

function handleInstallPrompt(open: boolean): void {
  if (!open) updates.dismissInstallPrompt()
}

function handleNotesDialog(open: boolean): void {
  if (!open) updates.closeNotesDialog()
}

function handleDownloadFromNotesDialog(): void {
  updates.closeNotesDialog()
  void updates.downloadAvailableUpdate()
}
</script>

<Dialog.Root open={updates.state.installPromptOpen} onOpenChange={handleInstallPrompt}>
  <Dialog.Layout class="sm:max-w-lg">
    {#snippet header()}
      <Dialog.Title>
        {m.settings_update_install_title({ version: updates.state.targetVersion ?? '' })}
      </Dialog.Title>
      <Dialog.Description>{m.settings_update_install_warning()}</Dialog.Description>
    {/snippet}
    {#if updates.state.targetVersion}
      <ProductUpdateNotesBody
        targetVersion={updates.state.targetVersion}
        channel={currentChannel}
        enabled={updates.state.installPromptOpen}
        maxHeightClass="max-h-64" />
    {/if}
    {#if updates.state.downloadedReleaseUrl}
      {@const downloadedReleaseUrl = updates.state.downloadedReleaseUrl}
      <button
        type="button"
        class="inline-flex w-fit items-center gap-1.5 text-sm font-medium text-primary underline-offset-4 hover:underline"
        onclick={() => void openExternalUrl(downloadedReleaseUrl)}>
        <ExternalLinkIcon class="size-3.5" aria-hidden="true" />
        {m.settings_update_view_on_github()}
      </button>
    {/if}
    {#if updates.state.error}
      <Alert.Root variant="destructive">
        <Alert.Description>{m.settings_update_install_failed({ message: updates.state.error })}</Alert.Description>
      </Alert.Root>
    {/if}
    {#snippet footer()}
      <Button type="button" onclick={() => void updates.installDownloadedUpdate()}>
        {m.settings_update_install()}
      </Button>
    {/snippet}
  </Dialog.Layout>
</Dialog.Root>

<Dialog.Root open={Boolean(updates.notesDialog)} onOpenChange={handleNotesDialog}>
  {#if updates.notesDialog}
    {@const target = updates.notesDialog}
    {@const currentVersion = updates.status?.current_version ?? null}
    <Dialog.Layout class="sm:max-w-2xl">
      {#snippet header()}
        <Dialog.Title>{m.settings_update_notes_dialog_title({ version: target.version })}</Dialog.Title>
        <Dialog.Description>
          {#if currentVersion && currentVersion !== target.version}
            {m.settings_update_notes_dialog_range({ current: currentVersion, target: target.version })}
          {:else}
            {m.settings_update_notes_dialog_current()}
          {/if}
        </Dialog.Description>
      {/snippet}
      <ProductUpdateNotesBody targetVersion={target.version} channel={currentChannel} enabled />
      {#snippet footer()}
        {#if notesDialogReleaseUrl}
          {@const externalUrl = notesDialogReleaseUrl}
          <Button type="button" variant="outline" class="sm:me-auto" onclick={() => void openExternalUrl(externalUrl)}>
            <ExternalLinkIcon data-icon="inline-start" />{m.settings_update_view_on_github()}
          </Button>
        {/if}
        <Button type="button" variant="outline" onclick={() => updates.closeNotesDialog()}>
          {m.common_close()}
        </Button>
        {#if canDownloadFromNotesDialog}
          <Button type="button" onclick={handleDownloadFromNotesDialog}>
            <DownloadIcon data-icon="inline-start" />{m.settings_update_download()}
          </Button>
        {/if}
      {/snippet}
    </Dialog.Layout>
  {/if}
</Dialog.Root>

{#if showInstallingOverlay}
  <div class="fixed inset-0 z-50 grid place-items-center bg-background/85 backdrop-blur-sm" aria-live="assertive">
    <div class="grid justify-items-center gap-3 rounded-xl border bg-popover p-6 shadow-xl">
      <Spinner class="size-6" />
      <p class="font-medium">
        {m.settings_update_installing({ version: updates.state.targetVersion ?? '' })}
      </p>
    </div>
  </div>
{/if}
