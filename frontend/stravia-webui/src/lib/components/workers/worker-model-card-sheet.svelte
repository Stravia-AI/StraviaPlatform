<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import DownloadIcon from '@lucide/svelte/icons/download'
import LockIcon from '@lucide/svelte/icons/lock'
import WrenchIcon from '@lucide/svelte/icons/wrench'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatBytes } from '#lib/format.js'
import type {
  DiscoverModelItem,
  DiscoverModelPackage,
  HubResolvedVariant,
  ModelCardApiResponse,
  WorkerDetailView,
} from '#lib/types/worker.js'
import {
  buildFilesFromCardVariant,
  buildFilesFromDiscoverPackage,
  deriveUpstreamLicenseUrl,
  downloadFileBlockMessage,
  hardwareFitPresentation,
  licenseClassPresentation,
  type ModelCardTarget,
} from '#lib/worker-models-workspace.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SafeMarkdown from '#lib/components/SafeMarkdown.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

interface Props {
  open?: boolean
  worker: WorkerDetailView
  target: ModelCardTarget | null
  onDownloadPackage?: (item: DiscoverModelItem, pkg: DiscoverModelPackage) => void
  onDownloadCardVariant?: (card: ModelCardApiResponse, variant: HubResolvedVariant) => void
  onOpenHubCredentials?: () => void
}

let {
  open = $bindable(false),
  worker,
  target,
  onDownloadPackage,
  onDownloadCardVariant,
  onOpenHubCredentials,
}: Props = $props()

const cardQuery = createQuery(() => ({
  queryKey: [
    'worker-model-card',
    worker.id,
    target?.hub ?? 'huggingface',
    target?.repo_id ?? '',
    target?.revision ?? '',
    target?.engine_family ?? '',
    target?.endpoint_base_url ?? '',
    Boolean(target?.delegate_to_worker),
  ],
  queryFn: () =>
    admin.workers.models.card(worker.id, {
      hub: target?.hub ?? 'huggingface',
      repo_id: target!.repo_id,
      revision: target?.revision ?? undefined,
      engine_family: target?.engine_family ?? undefined,
      endpoint_base_url: target?.endpoint_base_url ?? undefined,
      delegate_to_worker: target?.delegate_to_worker ?? undefined,
    }),
  enabled: Boolean(open && target?.repo_id),
  staleTime: 5 * 60_000,
}))

const card = $derived(cardQuery.data)
const discoverItem = $derived(target?.discoverItem ?? null)

const effectiveTasks = $derived((card?.tasks.length ? card.tasks : discoverItem?.tasks) ?? [])
const effectiveLanguages = $derived((card?.languages.length ? card.languages : discoverItem?.languages) ?? [])
const effectiveVoices = $derived(
  (card?.builtin_voices.length ? card.builtin_voices : discoverItem?.builtin_voices) ?? [],
)
const effectiveDefaultVoice = $derived(card?.default_voice ?? discoverItem?.default_voice ?? null)
const effectiveStreaming = $derived(Boolean(card?.supports_streaming || discoverItem?.supports_streaming))
const effectiveLicenseClass = $derived(card?.license_class ?? discoverItem?.license_class ?? 'unclear')
const effectiveLicenseId = $derived(card?.license_id ?? discoverItem?.license_id ?? null)
const effectiveGated = $derived(Boolean(card?.gated || discoverItem?.gated))
const effectiveFit = $derived(card?.hardware_fit ?? discoverItem?.hardware_fit ?? null)

const safeLicenseUrl = $derived(
  deriveUpstreamLicenseUrl(
    card?.license_url ?? discoverItem?.license_url,
    card?.hub ?? target?.hub,
    card?.repo_id ?? target?.repo_id,
  ),
)
</script>

<Sheet.Root bind:open>
  <Sheet.Content
    side="right"
    data-slot="worker-model-card-sheet"
    class="route-overlay-content w-full! gap-0 overflow-hidden p-0 sm:max-w-[40rem]!"
    closeLabel={m.common_close()}>
    <Sheet.Header class="border-b">
      <Sheet.Title>{target?.display_name || target?.repo_id || m.workers_card_title()}</Sheet.Title>
      {#if target?.repo_id}
        <div class="mt-1 flex flex-wrap items-center gap-2">
          <code class="font-technical text-xs text-muted-foreground break-all">{target.repo_id}</code>
          {#if card?.revision}
            <Badge variant="outline" class="font-technical text-[11px]">{card.revision}</Badge>
          {/if}
        </div>
      {/if}
    </Sheet.Header>

    <div class="route-overlay-body flex flex-col gap-6">
      {#if cardQuery.isPending}
        <div class="flex flex-col gap-3">
          <Skeleton class="h-6 w-48" />
          <Skeleton class="h-20 w-full" />
          <Skeleton class="h-40 w-full" />
        </div>
      {:else if cardQuery.isError}
        <RequestFailure
          title={m.workers_card_load_failed()}
          message={localizeBackendErrorMessage(cardQuery.error)}
          retry={() => cardQuery.refetch()}
          retrying={cardQuery.isFetching} />
      {:else if card}
        {@const licMeta = licenseClassPresentation(effectiveLicenseClass)}
        {@const fitMeta = effectiveFit ? hardwareFitPresentation(effectiveFit.tier) : null}

        <!-- Structured Capabilities, Hardware Fit & License Summary -->
        <section
          class="flex flex-col gap-3 rounded-lg border border-border bg-card p-3.5"
          aria-label={m.workers_card_metadata_section()}>
          <div class="flex flex-wrap items-center gap-2">
            {#if fitMeta}
              {#if fitMeta.tier === 'recommended' || fitMeta.tier === 'insufficient_memory'}
                <StatusIndicator compact tone={fitMeta.tone} label={fitMeta.label} />
              {:else}
                <Badge variant={fitMeta.tier === 'compatible' ? 'secondary' : 'outline'} class="text-[11px]">
                  {fitMeta.label}
                </Badge>
              {/if}
            {/if}

            <Badge variant={licMeta.tone === 'warning' ? 'outline' : 'secondary'} class="gap-1 text-[11px]">
              {effectiveLicenseId || licMeta.label}
            </Badge>

            {#if effectiveGated}
              <Badge variant="outline" class="gap-1 border-warning/40 text-[11px] text-warning">
                <LockIcon class="size-3" />{m.workers_license_gated_badge()}
              </Badge>
            {/if}

            {#each effectiveTasks as task (task)}
              <Badge variant="outline" class="font-technical text-[11px] uppercase">{task}</Badge>
            {/each}

            {#if effectiveStreaming}
              <Badge variant="secondary" class="text-[11px]">{m.workers_discover_streaming_badge()}</Badge>
            {/if}
          </div>

          {#if effectiveFit}
            <p class="font-technical text-xs text-muted-foreground tabular-nums">
              {m.workers_card_vram_estimate({
                estimated: formatBytes(effectiveFit.estimated_vram_bytes),
                available:
                  effectiveFit.available_memory_bytes != null ? formatBytes(effectiveFit.available_memory_bytes) : '—',
              })}
              {#if effectiveFit.active_backend}
                · {effectiveFit.active_backend.toUpperCase()}
              {/if}
            </p>
            {#if effectiveFit.tier === 'engine_unavailable'}
              <div class="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
                <span>{m.workers_discover_engine_missing_hint()}</span>
                <Button
                  variant="outline"
                  size="xs"
                  href={`${resolve(`admin/workers/${encodeURIComponent(worker.id)}`)}?view=overview#worker-components`}
                  onclick={() => (open = false)}>
                  <WrenchIcon data-icon="inline-start" />{m.workers_discover_install_engine_action()}
                </Button>
              </div>
            {/if}
          {/if}

          {#if effectiveLanguages.length > 0}
            <div class="flex flex-wrap items-baseline gap-1.5 text-xs">
              <span class="font-medium text-muted-foreground">{m.workers_card_languages()}</span>
              <span class="font-technical text-foreground">{effectiveLanguages.join(', ')}</span>
            </div>
          {/if}

          {#if effectiveVoices.length > 0 || effectiveDefaultVoice}
            <div class="flex flex-wrap items-center gap-1.5 text-xs">
              <span class="font-medium text-muted-foreground">{m.workers_card_voices()}</span>
              {#if effectiveDefaultVoice}
                <Badge variant="default" class="font-technical text-[11px]">
                  {effectiveDefaultVoice} ({m.workers_default_placeholder()})
                </Badge>
              {/if}
              {#each effectiveVoices.filter((v) => v !== effectiveDefaultVoice).slice(0, 12) as voice (voice)}
                <Badge variant="outline" class="font-technical text-[11px]">{voice}</Badge>
              {/each}
              {#if effectiveVoices.length > 13}
                <span class="font-technical text-muted-foreground">+{effectiveVoices.length - 13}</span>
              {/if}
            </div>
          {/if}

          <div class="flex flex-wrap items-center justify-between gap-2 border-t border-border/70 pt-2 text-xs">
            <div class="flex flex-wrap items-center gap-2">
              <span class="text-muted-foreground">{m.workers_license_commercial_label()}</span>
              <StatusIndicator compact tone={licMeta.tone} label={licMeta.label} />
              {#if safeLicenseUrl}
                <a
                  href={safeLicenseUrl}
                  target="_blank"
                  rel="external noopener noreferrer"
                  referrerpolicy="no-referrer"
                  class="inline-flex items-center gap-0.5 text-primary hover:underline">
                  {m.workers_license_view_upstream()}
                  <ArrowUpRightIcon class="size-3" />
                </a>
              {/if}
            </div>

            {#if effectiveGated}
              <div class="flex items-center gap-2">
                <StatusIndicator
                  compact
                  tone={card.gated_token_configured ? 'healthy' : 'warning'}
                  label={card.gated_token_configured
                    ? m.workers_license_token_configured()
                    : m.workers_license_token_missing()} />
                {#if !card.gated_token_configured && onOpenHubCredentials}
                  <Button type="button" variant="outline" size="xs" onclick={onOpenHubCredentials}>
                    {m.workers_license_configure_token()}
                  </Button>
                {/if}
              </div>
            {/if}
          </div>
        </section>

        <!-- Quantization / File Variants Download Matrix -->
        {#if discoverItem && discoverItem.packages.length > 0}
          <section class="flex flex-col gap-2" aria-labelledby="card-variants-heading">
            <h3 id="card-variants-heading" class="font-structural text-sm font-semibold text-foreground">
              {m.workers_card_variants_title()}
            </h3>
            <div class="divide-y divide-border rounded-lg border border-border">
              {#each discoverItem.packages as pkg (pkg.package_id)}
                {@const pkgFit = hardwareFitPresentation(pkg.hardware_fit.tier)}
                {@const pkgFiles = buildFilesFromDiscoverPackage(discoverItem, pkg)}
                <div class="flex flex-wrap items-center justify-between gap-3 px-3 py-2.5">
                  <div class="min-w-0 flex-1 space-y-0.5">
                    <div class="flex flex-wrap items-center gap-2">
                      <span class="text-xs font-medium text-foreground">{pkg.label || pkg.package_id}</span>
                      {#if pkg.quant}
                        <Badge variant="outline" class="font-technical text-[11px] uppercase">{pkg.quant}</Badge>
                      {/if}
                      {#if pkg.available_hubs?.includes('modelscope')}
                        <Badge variant="secondary" class="text-[11px]">{m.workers_discover_mirror_cn_badge()}</Badge>
                      {/if}
                      {#if pkgFit.tier === 'recommended' || pkgFit.tier === 'insufficient_memory'}
                        <StatusIndicator compact tone={pkgFit.tone} label={pkgFit.label} />
                      {:else}
                        <Badge variant={pkgFit.tier === 'compatible' ? 'secondary' : 'outline'} class="text-[11px]">
                          {pkgFit.label}
                        </Badge>
                      {/if}
                    </div>
                    <p class="font-technical text-xs text-muted-foreground tabular-nums">
                      {pkg.weight_bytes > 0 ? formatBytes(pkg.weight_bytes) : m.workers_discover_size_unknown()}
                      {#if pkg.hardware_fit.estimated_vram_bytes > 0}
                        · {m.workers_card_est_vram_short({ bytes: formatBytes(pkg.hardware_fit.estimated_vram_bytes) })}
                      {/if}
                    </p>
                    {#if !pkgFit.requiresEngineInstall && !pkgFiles.ok}
                      <p class="text-xs text-muted-foreground">
                        {pkg.download_block_reason && pkg.download_block_reason !== 'metadata_missing'
                          ? pkg.download_block_reason
                          : downloadFileBlockMessage(pkgFiles.reason)}
                      </p>
                    {/if}
                  </div>

                  {#if pkgFit.requiresEngineInstall}
                    <Button
                      variant="outline"
                      size="xs"
                      href={`${resolve(`admin/workers/${encodeURIComponent(worker.id)}`)}?view=overview#worker-components`}
                      onclick={() => (open = false)}>
                      {m.workers_discover_install_engine_action()}
                    </Button>
                  {:else if onDownloadPackage}
                    <Button
                      type="button"
                      variant={pkgFit.requiresSoftConfirm ? 'outline' : 'default'}
                      size="xs"
                      disabled={!pkgFiles.ok}
                      onclick={() => onDownloadPackage?.(discoverItem, pkg)}>
                      <DownloadIcon data-icon="inline-start" />{m.workers_discover_download_action()}
                    </Button>
                  {/if}
                </div>
              {/each}
            </div>
          </section>
        {:else if card.variants.length > 0}
          <section class="flex flex-col gap-2" aria-labelledby="card-variants-heading">
            <h3 id="card-variants-heading" class="font-structural text-sm font-semibold text-foreground">
              {m.workers_card_variants_title()}
            </h3>
            <div class="divide-y divide-border rounded-lg border border-border">
              {#each card.variants as variant (variant.filename)}
                {@const varFit = hardwareFitPresentation(variant.hardware_fit.tier)}
                {@const varFiles = buildFilesFromCardVariant(card, variant)}
                <div class="flex flex-wrap items-center justify-between gap-3 px-3 py-2.5">
                  <div class="min-w-0 flex-1 space-y-0.5">
                    <div class="flex flex-wrap items-center gap-2">
                      <span class="font-technical text-xs font-medium text-foreground wrap-anywhere">
                        {variant.filename}
                      </span>
                      {#if varFit.tier === 'recommended' || varFit.tier === 'insufficient_memory'}
                        <StatusIndicator compact tone={varFit.tone} label={varFit.label} />
                      {:else}
                        <Badge variant={varFit.tier === 'compatible' ? 'secondary' : 'outline'} class="text-[11px]">
                          {varFit.label}
                        </Badge>
                      {/if}
                    </div>
                    <p class="font-technical text-xs text-muted-foreground tabular-nums">
                      {formatBytes(variant.size_bytes)} · {m.workers_card_est_vram_short({
                        bytes: formatBytes(variant.hardware_fit.estimated_vram_bytes),
                      })}
                    </p>
                    {#if !varFit.requiresEngineInstall && !varFiles.ok}
                      <p class="text-xs text-muted-foreground">{downloadFileBlockMessage(varFiles.reason)}</p>
                    {/if}
                  </div>

                  {#if varFit.requiresEngineInstall}
                    <Button
                      variant="outline"
                      size="xs"
                      href={`${resolve(`admin/workers/${encodeURIComponent(worker.id)}`)}?view=overview#worker-components`}
                      onclick={() => (open = false)}>
                      {m.workers_discover_install_engine_action()}
                    </Button>
                  {:else if onDownloadCardVariant}
                    <Button
                      type="button"
                      variant={varFit.requiresSoftConfirm ? 'outline' : 'default'}
                      size="xs"
                      disabled={!varFiles.ok}
                      onclick={() => onDownloadCardVariant?.(card, variant)}>
                      <DownloadIcon data-icon="inline-start" />{m.workers_discover_download_action()}
                    </Button>
                  {/if}
                </div>
              {/each}
            </div>
          </section>
        {/if}

        <!-- Strictly Sanitized README rendered declaratively (ZERO {@html}, ZERO external <img>) -->
        <section class="flex flex-col gap-2" aria-labelledby="card-readme-heading">
          <h3 id="card-readme-heading" class="font-structural text-sm font-semibold text-foreground">
            {m.workers_card_readme_title()}
          </h3>
          <div class="rounded-lg border border-border bg-background/60 p-4">
            <SafeMarkdown markdown={card.sanitized_markdown} blockedExternalImages={card.blocked_external_images} />
          </div>
        </section>
      {/if}
    </div>
  </Sheet.Content>
</Sheet.Root>
