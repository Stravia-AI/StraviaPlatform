<script lang="ts">
import { browser } from '$app/env'
import * as m from '#lib/paraglide/messages.js'
import { tick } from 'svelte'
import ArrowRightIcon from '@lucide/svelte/icons/arrow-right'
import CircleArrowUpIcon from '@lucide/svelte/icons/circle-arrow-up'
import CircleCheckIcon from '@lucide/svelte/icons/circle-check'
import DownloadIcon from '@lucide/svelte/icons/download'
import FileTextIcon from '@lucide/svelte/icons/file-text'
import InfoIcon from '@lucide/svelte/icons/info'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import {
  pendingProviderWrites,
  verifyProviderSnapshot,
  workerNeedsVerification,
  admin,
  PROXY_MODE_SYSTEM,
} from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import ProxySelect from '#lib/components/proxy-select.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { isPrereleaseVersion, supportsInAppInstallProgress, type UpdateChannel } from '#lib/product-update.js'
import { getProductUpdateCoordinator } from '#lib/product-update.svelte.js'

const queryClient = useQueryClient()

const proxyPreferenceQuery = createQuery(() => ({
  queryKey: ['setting', 'update_proxy_mode'],
  queryFn: ({ signal }) => admin.settings.get('update_proxy_mode', signal),
}))

const proxyMode = $derived(
  proxyPreferenceQuery.data?.setting.key === 'update_proxy_mode'
    ? proxyPreferenceQuery.data.setting.value
    : PROXY_MODE_SYSTEM,
)
let savingProxy = $state(false)
let proxyError = $state('')
let retryProxyMode = $state<string>()

const pendingSettings = pendingProviderWrites(queryClient, 'setting')
async function selectProxyMode(nextMode: string): Promise<void> {
  if (pendingSettings.has('update_proxy_mode')) return
  if (savingProxy || proxyPreferenceQuery.data === undefined || nextMode === proxyMode) return
  savingProxy = true
  proxyError = ''
  retryProxyMode = nextMode
  try {
    const saved = await admin.settings.set(proxyPreferenceQuery.data.revision, {
      key: 'update_proxy_mode',
      value: nextMode,
    })
    queryClient.setQueryData(['setting', 'update_proxy_mode'], saved)
    void queryClient.invalidateQueries({ queryKey: ['outbound-proxy-settings'] })
    retryProxyMode = undefined
  } catch (error) {
    if (
      workerNeedsVerification(error) ||
      (error && typeof error === 'object' && 'status' in error && error.status === 409)
    )
      void verifyProviderSnapshot(queryClient, 'setting', 'update_proxy_mode')
    proxyError = localizeBackendErrorMessage(error)
  } finally {
    savingProxy = false
  }
}

const updates = getProductUpdateCoordinator()
const available = $derived(updates.status?.available_update ?? null)
const checking = $derived(updates.state.phase === 'checking')
const checkUnavailable = $derived(updates.status?.last_failure?.code === 'UPDATE_CHECK_DISABLED')
const busy = $derived(['downloading', 'installing'].includes(updates.state.phase))
const currentChannel = $derived<UpdateChannel>(updates.status?.channel ?? 'release')
const showPrereleaseFallbackNote = $derived(
  Boolean(
    updates.status && updates.status.channel === 'release' && isPrereleaseVersion(updates.status.current_version),
  ),
)
const channelOptions = $derived<readonly SegmentedControlOption<UpdateChannel>[]>([
  { value: 'release', label: m.settings_update_channel_release() },
  { value: 'beta', label: m.settings_update_channel_beta() },
])

let savingChannel = $state(false)
let channelError = $state('')
let retryChannel = $state<UpdateChannel>()
let channelGroupEl = $state<HTMLDivElement | null>(null)
const channelDisabled = $derived(savingChannel || busy || !updates.status)
const showInstallingProgress = $derived(supportsInAppInstallProgress(browser ? navigator.userAgent : ''))
const progressPercent = $derived.by(() => {
  const total = updates.state.totalBytes

  if (!total || total <= 0) return null

  return Math.min(100, Math.round((updates.state.downloadedBytes / total) * 100))
})

const lastChecked = $derived(
  updates.status?.last_success_at && Number.isFinite(Date.parse(updates.status.last_success_at))
    ? new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' }).format(
        new Date(updates.status.last_success_at),
      )
    : m.settings_update_never_checked(),
)
const hasVersionNotice = $derived(
  Boolean(
    (updates.status?.skipped && available) ||
    (!checkUnavailable && (!updates.status?.last_success_at || updates.status?.last_failure)) ||
    available?.download_error ||
    updates.state.phase === 'downloading' ||
    updates.state.phase === 'downloaded' ||
    (updates.state.phase === 'installing' && showInstallingProgress) ||
    (updates.state.phase === 'error' && updates.state.error),
  ),
)

function focusChannelOption(channel: UpdateChannel): void {
  channelGroupEl?.querySelector<HTMLButtonElement>(`button[value="${channel}"]`)?.focus()
}

async function selectChannel(nextChannel: UpdateChannel): Promise<void> {
  if (savingChannel || busy || !updates.status || nextChannel === updates.status.channel) return
  const shouldRestoreFocus = Boolean(document.activeElement && channelGroupEl?.contains(document.activeElement))
  savingChannel = true
  channelError = ''
  retryChannel = nextChannel
  try {
    await updates.setChannel(nextChannel)
    retryChannel = undefined
    void queryClient.invalidateQueries({ queryKey: ['plugin-sources'] })
    void queryClient.invalidateQueries({ queryKey: ['plugin-marketplace'] })
    void queryClient.invalidateQueries({ queryKey: ['product-update-notes'] })
    void updates.silentCheck().finally(() => {
      void queryClient.invalidateQueries({ queryKey: ['product-update-notes'] })
    })
  } catch (error) {
    channelError = localizeBackendErrorMessage(error)
  } finally {
    savingChannel = false
    if (shouldRestoreFocus) {
      await tick()
      if (
        !channelDisabled &&
        (!document.activeElement ||
          document.activeElement === document.body ||
          channelGroupEl?.contains(document.activeElement))
      ) {
        focusChannelOption(currentChannel)
      }
    }
  }
}

async function checkNow(): Promise<void> {
  const result = await updates.manualCheck()
  void queryClient.invalidateQueries({ queryKey: ['product-update-notes'] })
  if (result === 'up-to-date') toast.success(m.settings_update_up_to_date())
  else if (result === 'available' && updates.status?.available_update) {
    const version = updates.status.available_update.version
    // 右下角更新卡片已展示同一版本时不重复弹顶部确认，避免上下双 toast。
    if (updates.notification?.version !== version) {
      toast.success(m.settings_update_available({ version }))
    }
  } else if (result === 'error') {
    toast.error(
      m.settings_update_check_failed({
        message: updates.state.error ?? updates.status?.last_failure?.message ?? 'Unknown error',
      }),
    )
  }
}
</script>

{#snippet checkButton()}
  <Button
    type="button"
    variant="outline"
    size="sm"
    disabled={checking || busy || savingChannel}
    onclick={() => void checkNow()}>
    {#if checking}<Spinner data-icon="inline-start" />{:else}<RefreshCwIcon data-icon="inline-start" />{/if}
    {checking ? m.settings_update_checking() : m.settings_update_check_now()}
  </Button>
{/snippet}

<SettingsSection id="updates" title={m.settings_update()}>
  <SettingRow title={m.settings_version()}>
    <div
      class={available
        ? 'flex min-w-0 flex-col items-start gap-y-2 @min-[32rem]/setting-row:items-end'
        : 'flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2 @min-[32rem]/setting-row:justify-end'}>
      <div class="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 @min-[32rem]/setting-row:justify-end">
        <span class="flex min-w-0 flex-wrap items-center gap-2 font-technical text-sm tabular-nums">
          <span class="break-all">{updates.status?.current_version ?? '–'}</span>
          {#if available}
            <ArrowRightIcon class="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
            <span class="break-all text-primary">{available.version}</span>
          {/if}
        </span>
        {#if available}
          <span class="inline-flex items-center gap-1.5 text-sm font-medium text-primary">
            <CircleArrowUpIcon class="size-4" aria-hidden="true" />{m.settings_update_status_available()}
          </span>
        {:else if updates.status?.last_failure && !checkUnavailable}
          <span class="inline-flex items-center gap-1.5 text-sm font-medium text-destructive">
            <TriangleAlertIcon class="size-4" aria-hidden="true" />{m.settings_update_status_failed()}
          </span>
        {:else if updates.status?.check_status === 'up-to-date'}
          <span class="inline-flex items-center gap-1.5 text-sm text-muted-foreground">
            <CircleCheckIcon class="size-4" aria-hidden="true" />{m.settings_update_status_current()}
          </span>
        {/if}
        {#if checkUnavailable}
          <!-- 开发版没有在线检查：只说明一次，不提供禁用的按钮。 -->
          <span role="status" class="inline-flex items-center gap-1.5 text-sm text-muted-foreground">
            <InfoIcon class="size-4" aria-hidden="true" />{m.settings_update_check_unavailable()}
          </span>
        {/if}
      </div>
      {#if !checkUnavailable}
        <div class="flex min-w-0 flex-wrap items-center gap-2 @min-[32rem]/setting-row:justify-end">
          {#if !available && updates.status?.current_version}
            {@const currentVersion = updates.status.current_version}
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onclick={() => updates.openNotesDialog(currentVersion, null)}>
              <FileTextIcon data-icon="inline-start" />{m.settings_update_notes()}
            </Button>
          {/if}
          {@render checkButton()}
          {#if !busy}
            {#if available}
              {#if updates.status?.skipped}
                <Button type="button" variant="ghost" size="sm" onclick={() => void updates.clearSkippedVersion()}>
                  {m.settings_update_restore_notifications()}
                </Button>
              {:else}
                <Button type="button" variant="ghost" size="sm" onclick={() => void updates.skipAvailableVersion()}>
                  {m.settings_update_skip()}
                </Button>
              {/if}
              <Button
                type="button"
                variant="outline"
                size="sm"
                onclick={() => updates.openNotesDialog(available.version, available.release_url)}>
                <FileTextIcon data-icon="inline-start" />{m.settings_update_view_release()}
              </Button>
            {/if}
            {#if updates.state.phase === 'downloaded'}
              <Button type="button" size="sm" onclick={() => updates.requestInstallPrompt()}>
                {m.settings_update_install()}
              </Button>
            {/if}
            {#if available && updates.status?.download_supported && available.download_available && (updates.state.phase !== 'downloaded' || updates.state.targetVersion !== available.version)}
              <Button type="button" size="sm" onclick={() => void updates.downloadAvailableUpdate()}>
                <DownloadIcon data-icon="inline-start" />{updates.state.phase === 'error'
                  ? m.settings_update_retry_download()
                  : m.settings_update_download()}
              </Button>
            {/if}
          {/if}
        </div>
      {/if}
    </div>
  </SettingRow>

  {#if hasVersionNotice}
    <div class="flex flex-col gap-3 px-4 pb-3">
      {#if updates.status?.skipped && available}
        <p role="status" class="text-sm text-muted-foreground">{m.settings_update_skipped()}</p>
      {/if}
      {#if !checkUnavailable && (!updates.status?.last_success_at || updates.status?.last_failure)}
        <p class="text-xs text-muted-foreground">
          {m.settings_update_last_checked()} <span class="tabular-nums">{lastChecked}</span>
        </p>
      {/if}

      {#if updates.status?.last_failure && !checkUnavailable}
        <Alert.Root variant="destructive">
          <Alert.Description>
            {m.settings_update_check_failed({ message: updates.status.last_failure.message })}
          </Alert.Description>
        </Alert.Root>
      {/if}

      {#if available?.download_error}
        <Alert.Root variant="destructive">
          <Alert.Description>{available.download_error}</Alert.Description>
        </Alert.Root>
      {/if}

      {#if updates.state.phase === 'downloading'}
        <div class="grid gap-2" aria-live="polite">
          <div class="flex items-center justify-between gap-3 text-sm">
            <span>{m.settings_update_downloading({ version: updates.state.targetVersion ?? '' })}</span>
            {#if progressPercent != null}<span class="font-technical tabular-nums">{progressPercent}%</span>{/if}
          </div>
          <Progress
            value={progressPercent}
            aria-label={m.settings_update_downloading({ version: updates.state.targetVersion ?? '' })} />
        </div>
      {:else if updates.state.phase === 'downloaded'}
        <Alert.Root role="status">
          <Alert.Description>
            {m.settings_update_downloaded({ version: updates.state.targetVersion ?? '' })}
          </Alert.Description>
        </Alert.Root>
        {#if updates.state.error}
          <Alert.Root variant="destructive">
            <Alert.Description>{m.settings_update_install_failed({ message: updates.state.error })}</Alert.Description>
          </Alert.Root>
        {/if}
      {:else if updates.state.phase === 'installing' && showInstallingProgress}
        <Alert.Root role="status" aria-live="assertive">
          <Spinner />
          <Alert.Description>
            {m.settings_update_installing({ version: updates.state.targetVersion ?? '' })}
          </Alert.Description>
        </Alert.Root>
      {:else if updates.state.phase === 'error' && updates.state.error}
        <Alert.Root variant="destructive">
          <Alert.Description>{updates.state.error}</Alert.Description>
        </Alert.Root>
      {/if}
    </div>
  {/if}

  <!-- 开发版不检查也不下载更新，更新通道与更新代理偏好与之无关；已保存的偏好值保留。 -->
  {#if !checkUnavailable}
    <SettingRow
      title={m.settings_update_channel()}
      hint={m.settings_update_channel_hint()}
      description={showPrereleaseFallbackNote ? m.settings_update_channel_prerelease_note() : undefined}
      class={hasVersionNotice ? 'border-t border-border/60' : undefined}>
      {#snippet children({ descriptionId })}
        {#if savingChannel}<Spinner class="shrink-0" aria-label={m.settings_saving()} />{/if}
        <SegmentedControl
          bind:ref={channelGroupEl}
          id="update-channel"
          options={channelOptions}
          value={currentChannel}
          onValueChange={(value: UpdateChannel) => void selectChannel(value)}
          ariaLabel={m.settings_update_channel()}
          ariaDescribedby={descriptionId}
          disabled={channelDisabled}
          busy={savingChannel} />
      {/snippet}
    </SettingRow>
    {#if channelError}
      <div class="px-4 pb-3">
        <RequestFailure
          title={m.settings_update_channel_save_failed()}
          message={channelError}
          retry={() => {
            if (retryChannel !== undefined) void selectChannel(retryChannel)
          }}
          retrying={savingChannel} />
      </div>
    {/if}
    {#if proxyPreferenceQuery.error}
      <div class="border-t border-border/60 p-4">
        <RequestFailure
          title={m.settings_update_proxy_load_failed()}
          message={localizeBackendErrorMessage(proxyPreferenceQuery.error)}
          retry={() => void proxyPreferenceQuery.refetch()}
          retrying={proxyPreferenceQuery.isFetching} />
      </div>
    {:else if proxyPreferenceQuery.isPending}
      <p
        role="status"
        class="flex items-center gap-2 border-t border-border/60 px-4 py-3 text-sm text-muted-foreground">
        <Spinner />{m.common_loading()}
      </p>
    {:else}
      <SettingRow
        title={m.settings_update_proxy()}
        hint={m.settings_update_proxy_hint()}
        labelFor="update-proxy-mode"
        controlSize="setting"
        class={channelError ? 'border-t border-border/60' : undefined}>
        {#snippet children({ titleId })}
          {#if savingProxy}<Spinner class="shrink-0" aria-label={m.settings_saving()} />{/if}
          <ProxySelect
            id="update-proxy-mode"
            class="flex-1"
            value={proxyMode}
            disabled={savingProxy}
            ariaLabelledby={titleId}
            onchange={(next: string) => void selectProxyMode(next)} />
        {/snippet}
      </SettingRow>
    {/if}
    {#if proxyError}
      <div class="px-4 pb-3">
        <RequestFailure
          title={m.settings_update_proxy_save_failed()}
          message={proxyError}
          retry={() => {
            if (retryProxyMode !== undefined) void selectProxyMode(retryProxyMode)
          }}
          retrying={savingProxy} />
      </div>
    {/if}
  {/if}
</SettingsSection>
