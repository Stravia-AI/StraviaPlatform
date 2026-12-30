<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { openExternalUrl } from '#lib/open-external.js'
import type { PluginPreview, PluginSource } from '#lib/types.js'
import { cn } from '#lib/utils.js'
import ProviderMark from '#lib/components/provider-mark.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import { Label } from '#lib/components/ui/label/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { bindingLabel, capabilityLabel, networkPermissionContext, sourceLabel } from './marketplace-rows.js'

interface Props {
  open: boolean
  preview: PluginPreview | undefined
  previewPreviousSource: PluginSource | undefined
  repairQueueCount: number
  confirming: boolean
  confirmError: string | undefined
  allowDataDiscard: boolean
  locked: (vendorId: string) => boolean
  onOpenChange: (open: boolean) => void
  onRetry: () => void
  onConfirm: () => void
}

let {
  open,
  preview,
  previewPreviousSource,
  repairQueueCount,
  confirming,
  confirmError,
  allowDataDiscard = $bindable(false),
  locked,
  onOpenChange,
  onRetry,
  onConfirm,
}: Props = $props()

let previewCancel = $state<HTMLButtonElement | null>(null)

function focusPreviewCancel(event: Event): void {
  event.preventDefault()
  requestAnimationFrame(() => previewCancel?.focus())
}

const dataDiscardRequired = $derived((preview?.discarded_data.length ?? 0) > 0)
const retiredConnections = $derived(preview?.retired_channel_providers ?? [])
const applyBlocked = $derived(retiredConnections.length > 0 || (dataDiscardRequired && !allowDataDiscard))
// 同源更新不重复显示「原来源」；只有跨来源替换或从随附/本地迁出时才需要提示。
const previewSourceChanged = $derived(
  preview?.previous_origin
    ? preview.previous_origin.source_id !== preview.origin?.source_id
    : previewPreviousSource !== undefined && previewPreviousSource !== preview?.target_source,
)
const addedPermissions = $derived(preview?.network_permissions.filter((item) => item.added) ?? [])
const retainedPermissions = $derived(preview?.network_permissions.filter((item) => !item.added) ?? [])
const removedPermissions = $derived(preview?.removed_network_permissions ?? [])
const networkChanges = $derived(addedPermissions.length + removedPermissions.length)
const discardKindCount = $derived(
  preview?.discarded_data.reduce((total, discard) => total + discard.kinds.length, 0) ?? 0,
)
const sessionsCancelled = $derived(
  Boolean(preview?.cancels_active_operations && (preview?.affected_auth_sessions ?? 0) > 0),
)
const hasRisks = $derived(
  Boolean(preview) &&
    (retiredConnections.length > 0 ||
      dataDiscardRequired ||
      networkChanges > 0 ||
      (preview?.affected_bindings.length ?? 0) > 0 ||
      Boolean(preview?.cancels_active_operations) ||
      sessionsCancelled ||
      ((preview?.affected_providers.length ?? 0) > 0 && !preview?.inherits_credentials)),
)
const networkTileValue = $derived.by(() => {
  if (!preview || networkChanges === 0) return m.vendor_plugins_preview_impact_none()
  const parts: string[] = []
  if (addedPermissions.length > 0) parts.push(`+${addedPermissions.length}`)
  if (removedPermissions.length > 0) parts.push(`−${removedPermissions.length}`)
  return parts.join(' / ')
})
const safeNotes = $derived.by(() => {
  if (!preview) return []
  const notes: string[] = []
  if (preview.affected_providers.length === 0) {
    notes.push(m.vendor_plugins_preview_no_connections())
  } else if (preview.inherits_credentials) {
    notes.push(m.vendor_plugins_preview_safe_credentials({ count: preview.affected_providers.length }))
  }
  if (!preview.cancels_active_operations) {
    notes.push(m.vendor_plugins_preview_safe_operations())
  }
  if (!sessionsCancelled) {
    notes.push(m.vendor_plugins_preview_auth_sessions_none())
  }
  if (preview.affected_bindings.length === 0) {
    notes.push(m.vendor_plugins_preview_binding_none())
  }
  if (preview.discarded_data.length === 0) {
    notes.push(m.vendor_plugins_preview_data_compatible())
  }
  return notes
})
</script>

<Dialog.Root bind:open={() => open, onOpenChange}>
  {#if preview}
    <Dialog.Layout class="sm:max-w-xl" showCloseButton={!confirming} onOpenAutoFocus={focusPreviewCancel}>
      {#snippet header()}
        <Dialog.Title>{m.vendor_plugins_preview_title()}</Dialog.Title>
        {#if repairQueueCount}<Dialog.Description>
            {m.market_repair_remaining({ count: repairQueueCount })}
          </Dialog.Description>{/if}
      {/snippet}

      <div class="@container flex flex-col gap-4">
        <div class="flex min-w-0 flex-col gap-3">
          <div class="flex flex-wrap items-center gap-x-3 gap-y-1">
            <ProviderMark
              class="size-7 rounded-md text-xs"
              name={preview.name}
              svg={preview.icon_svg}
              logo={preview.vendor_id} />
            <div class="min-w-0">
              <h2 class="wrap-anywhere font-medium">{preview.name}</h2>
              <p class="font-technical wrap-anywhere text-xs text-muted-foreground">{preview.vendor_id}</p>
            </div>
            <span class="ms-auto flex min-w-0 flex-wrap items-center gap-2 wrap-anywhere text-sm tabular-nums">
              {#if preview.is_downgrade}<Badge variant="destructive">{m.vendor_plugins_preview_downgrade()}</Badge>{/if}
              {preview.previous_version
                ? m.vendor_plugins_preview_version_change({
                    previous: preview.previous_version,
                    next: preview.new_version,
                  })
                : m.vendor_plugins_preview_new_install({ version: preview.new_version })}
            </span>
          </div>
          <dl class="market-detail-list">
            <dt>{m.vendor_plugins_source_label()}</dt>
            <dd class="min-w-0">
              {#if preview.origin}<span class="break-words">{preview.origin.repository}</span> ·
                <button
                  type="button"
                  class="font-technical text-brand underline-offset-4 hover:underline"
                  onclick={() => void openExternalUrl(preview.origin!.release_url)}>
                  {preview.origin.release_tag}
                </button>{:else}{sourceLabel(preview.target_source)}{/if}
            </dd>
            {#if preview.origin}
              <dt>{m.plugin_sources_fingerprint()}</dt>
              <dd class="min-w-0">
                <TechnicalValue value={preview.origin.public_key_fingerprint} copyable />
              </dd>
            {/if}
            {#if previewSourceChanged}
              <dt>{m.market_previous_source()}</dt>
              <dd class="min-w-0 break-words">
                {preview.previous_origin?.repository ??
                  (previewPreviousSource ? sourceLabel(previewPreviousSource) : '')}
              </dd>
            {/if}
            <dt>{m.vendor_plugins_preview_author()}</dt>
            <dd>
              {preview.author ?? m.vendor_plugins_preview_author_unknown()}
              <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_author_unverified()}</p>
            </dd>
          </dl>
        </div>

        <div class="grid grid-cols-3 gap-2">
          <div class={cn('rounded-lg border p-3', networkChanges > 0 && 'border-warning/50')}>
            <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_impact_network()}</p>
            <p
              class={cn(
                'font-structural mt-1 text-base font-semibold tabular-nums',
                networkChanges > 0 && 'text-warning',
              )}>
              {networkTileValue}
            </p>
          </div>
          <div class={cn('rounded-lg border p-3', dataDiscardRequired && 'border-destructive/50')}>
            <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_impact_data()}</p>
            <p
              class={cn(
                'font-structural mt-1 text-base font-semibold tabular-nums',
                dataDiscardRequired && 'text-destructive',
              )}>
              {dataDiscardRequired
                ? m.vendor_plugins_preview_impact_data_count({ count: discardKindCount })
                : m.vendor_plugins_preview_impact_none()}
            </p>
          </div>
          <div
            class={cn(
              'rounded-lg border p-3',
              (preview.affected_bindings.length > 0 || sessionsCancelled) && 'border-warning/50',
            )}>
            <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_impact_scope()}</p>
            <p
              class={cn(
                'font-structural mt-1 text-base font-semibold',
                (preview.affected_bindings.length > 0 || sessionsCancelled) && 'text-warning',
              )}>
              {m.vendor_plugins_preview_scope_value({
                bindings: preview.affected_bindings.length,
                sessions: sessionsCancelled ? preview.affected_auth_sessions : 0,
              })}
            </p>
          </div>
        </div>

        {#if hasRisks}
          <section class="rounded-lg border border-warning/50 p-3" aria-labelledby="preview-risks-title">
            <h3 id="preview-risks-title" class="text-sm font-medium">
              {m.vendor_plugins_preview_risks_title()}
            </h3>
            <ul class="mt-2 flex flex-col gap-2.5 text-sm">
              {#if retiredConnections.length > 0}
                <li class="min-w-0">
                  <p class="font-medium whitespace-pre-line">{m.vendor_plugins_retired_channels()}</p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each retiredConnections as provider (provider.id)}
                      <li class="break-words">
                        {provider.name}
                        <span class="font-technical text-xs text-muted-foreground"> · {provider.id}</span>
                      </li>
                    {/each}
                  </ul>
                </li>
              {/if}
              {#each preview.discarded_data as discard (discard.provider.id)}
                <li class="min-w-0">
                  <p class="break-words">
                    <span class="font-medium">{discard.provider.name}</span>
                    <span class="font-technical text-xs text-muted-foreground"> · {discard.provider.id}</span>
                  </p>
                  <p class="mt-0.5 text-xs break-words text-muted-foreground">{discard.kinds.join(' · ')}</p>
                  {#if discard.recovery_actions.length > 0}
                    <p class="mt-0.5 text-xs break-words text-muted-foreground">
                      {m.vendor_plugins_preview_recovery_hint({ actions: discard.recovery_actions.join(' · ') })}
                    </p>
                  {/if}
                </li>
              {/each}
              {#if addedPermissions.length > 0}
                <li class="min-w-0">
                  <p class="font-medium">{m.vendor_plugins_preview_network_added_list()}</p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each addedPermissions as permission (`${permission.origin}:${permission.provider_id ?? ''}:${permission.configuration_field ?? ''}`)}
                      {@const context = networkPermissionContext(permission)}
                      <li class="min-w-0">
                        <span class="font-technical text-xs break-all">{permission.origin}</span>
                        {#if context.length > 0}
                          <span class="text-xs text-muted-foreground"> · {context.join(' · ')}</span>
                        {/if}
                      </li>
                    {/each}
                  </ul>
                </li>
              {/if}
              {#if removedPermissions.length > 0}
                <li class="min-w-0">
                  <p class="font-medium">{m.vendor_plugins_preview_network_removed_list()}</p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each removedPermissions as origin (origin)}
                      <li class="font-technical min-w-0 text-xs break-all">{origin}</li>
                    {/each}
                  </ul>
                </li>
              {/if}
              {#if preview.affected_bindings.length > 0}
                <li class="min-w-0">
                  <p class="font-medium">
                    {m.vendor_plugins_preview_binding_lost({ count: preview.affected_bindings.length })}
                  </p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each preview.affected_bindings as binding (`${binding.route_id}:${binding.provider_id}:${binding.capability}:${binding.upstream_model}`)}
                      <li class="min-w-0 text-xs">
                        <span class="font-technical break-words">{bindingLabel(binding)}</span>
                        <span class="text-muted-foreground"> · {capabilityLabel(binding.capability)}</span>
                      </li>
                    {/each}
                  </ul>
                  {#if !retiredConnections.length}
                    <p class="mt-1 text-xs text-muted-foreground">{m.vendor_plugins_preview_binding_warning()}</p>
                  {/if}
                </li>
              {/if}
              {#if preview.cancels_active_operations}
                <li class="min-w-0">
                  <p class="font-medium">
                    {m.vendor_plugins_preview_operations_cancelled({ count: preview.active_operations })}
                  </p>
                  <p class="mt-0.5 text-xs text-muted-foreground">
                    {m.vendor_plugins_preview_cancellation_limit()}
                  </p>
                </li>
              {/if}
              {#if sessionsCancelled}
                <li class="min-w-0">
                  <p class="font-medium">
                    {m.vendor_plugins_preview_auth_sessions_cancelled({ count: preview.affected_auth_sessions })}
                  </p>
                </li>
              {/if}
              {#if preview.affected_providers.length > 0 && !preview.inherits_credentials}
                <li class="min-w-0">
                  <p class="font-medium">{m.vendor_plugins_preview_credentials_not_inherited()}</p>
                </li>
              {/if}
            </ul>
          </section>
        {/if}

        {#if safeNotes.length > 0}
          <p class="text-xs text-muted-foreground">
            <span class="font-medium text-foreground">{m.vendor_plugins_preview_unaffected_label()}</span>
            · {safeNotes.join(' · ')}
          </p>
        {/if}

        {#if retainedPermissions.length > 0}
          <div class="min-w-0 text-xs" data-slot="plugin-retained-network">
            <p class="font-medium">{m.vendor_plugins_preview_network_retained_list()}</p>
            <ul class="mt-1 flex flex-col gap-1">
              {#each retainedPermissions as permission (`${permission.origin}:${permission.provider_id ?? ''}:${permission.configuration_field ?? ''}`)}
                {@const context = networkPermissionContext(permission)}
                <li class="min-w-0">
                  <span class="font-technical break-all">{permission.origin}</span>
                  {#if context.length > 0}
                    <span class="text-muted-foreground"> · {context.join(' · ')}</span>
                  {/if}
                </li>
              {/each}
            </ul>
          </div>
        {/if}

        {#if dataDiscardRequired}
          <div class="flex items-start gap-3 rounded-lg border border-warning/40 p-3">
            <Checkbox id="allow-plugin-data-discard" bind:checked={allowDataDiscard} disabled={confirming} />
            <Label for="allow-plugin-data-discard" class="leading-5 font-normal">
              {m.vendor_plugins_preview_allow_data_discard()}
            </Label>
          </div>
        {/if}

        {#if confirmError}
          <RequestFailure title={m.vendor_plugins_preview_failed()} message={confirmError} />
        {/if}
      </div>

      {#snippet footer()}
        <Button bind:ref={previewCancel} variant="outline" disabled={confirming} onclick={() => onOpenChange(false)}>
          {m.common_cancel()}
        </Button>
        {#if confirmError}
          <Button onclick={onRetry}>{m.common_retry()}</Button>
        {:else}
          <Button
            disabled={confirming || applyBlocked || !preview || locked(preview.vendor_id)}
            aria-busy={confirming}
            onclick={onConfirm}>
            {#if confirming}<Spinner data-icon="inline-start" />{/if}
            {confirming
              ? m.vendor_plugins_preview_confirming()
              : preview?.origin
                ? m.market_confirm_install({ name: preview.name, version: preview.new_version })
                : m.vendor_plugins_preview_confirm()}
          </Button>
        {/if}
      {/snippet}
    </Dialog.Layout>
  {/if}
</Dialog.Root>

<style>
/* 详情里的标签与值成对排列；窄弹窗时改为上下堆叠，避免长指纹挤压标签列。 */
.market-detail-list {
  overflow-wrap: anywhere;
  display: grid;
  grid-template-columns: minmax(7rem, max-content) minmax(0, 1fr);
  gap: 0.5rem 1rem;
  align-items: baseline;
  font-size: 0.8125rem;
}
.market-detail-list :global(dt) {
  color: var(--muted-foreground);
  font-size: 0.75rem;
}
@container (max-width: 26rem) {
  .market-detail-list {
    grid-template-columns: minmax(0, 1fr);
    gap: 0.125rem;
  }
  .market-detail-list :global(dd) {
    margin-bottom: 0.5rem;
  }
}
</style>
