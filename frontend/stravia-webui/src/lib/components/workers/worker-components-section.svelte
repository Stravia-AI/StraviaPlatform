<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import CircleCheckIcon from '@lucide/svelte/icons/circle-check'
import CircleXIcon from '@lucide/svelte/icons/circle-x'
import DownloadIcon from '@lucide/svelte/icons/download'
import InfoIcon from '@lucide/svelte/icons/info'
import PlusIcon from '@lucide/svelte/icons/plus'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import StethoscopeIcon from '@lucide/svelte/icons/stethoscope'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'

import { admin, isResourceConflictError } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { hasBrowserCapabilitySignal, isMacOsManagedSidecar } from '#lib/desktop-worker.js'
import { formatBytes } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { isSafeHttpUrl } from '#lib/safe-markdown.js'
import type {
  ComponentPreflightResult,
  ResourceBlocker,
  WorkerComponentItem,
  WorkerDetailView,
} from '#lib/types/worker.js'
import {
  componentProgressPercent,
  componentStageLabel,
  type LiveComponentJobState,
} from '#lib/worker-models-workspace.js'
import { buildPreflightReportSummary } from '#lib/worker-preflight.js'
import { formatAcceleratorBackend } from '#lib/workers.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  worker: WorkerDetailView
  /** Live SSE `component_job` state keyed by `component_id`. */
  liveJobs?: Readonly<Record<string, LiveComponentJobState>>
  onDismissLiveJob?: (componentId: string) => void
  /**
   * Optional pre-computed EE browser capability signal (derived from capabilities, components,
   * and extension tabs). Strictly `false` in CE so zero commercial guidance ever renders.
   */
  hasBrowserCapability?: boolean
}

let { worker, liveJobs = {}, onDismissLiveJob, hasBrowserCapability }: Props = $props()

const queryClient = useQueryClient()
const isOnline = $derived(worker.connection_state === 'online')
const isRevoked = $derived(worker.admin_state === 'revoked')
const actionsDisabled = $derived(!isOnline || isRevoked)

const componentsQuery = createQuery(() => ({
  queryKey: ['worker-components', worker.id],
  queryFn: () => admin.workers.components.list(worker.id),
}))

const componentsView = $derived(componentsQuery.data)
const components = $derived(componentsView?.components ?? [])
const showMacOsMixedUseGuidance = $derived(
  isMacOsManagedSidecar(worker) && (hasBrowserCapability ?? hasBrowserCapabilitySignal({ components })),
)
const addRemoteWorkerHref = `${resolve('/workers')}?create=remote`

// Per-component UI state (variant selection, preflight report, pending flags)
let selectedVariants = $state<Record<string, string>>({})
let preflightByComponent = $state<Record<string, ComponentPreflightResult>>({})
let preflightingId = $state<string | null>(null)
let installingId = $state<string | null>(null)

// Uninstall confirmation + 409 resource_in_use handling
let uninstallTarget = $state<WorkerComponentItem | null>(null)
let uninstallConfirmOpen = $state(false)
let uninstalling = $state(false)

let conflictOpen = $state(false)
let conflictTarget = $state<WorkerComponentItem | null>(null)
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)
let conflictForcing = $state(false)

function resolveSelectedVariant(item: WorkerComponentItem): string {
  const explicit = selectedVariants[item.component_id]
  if (explicit && item.available_variants.some((v) => v.variant === explicit)) return explicit
  if (item.installed_variant && item.available_variants.some((v) => v.variant === item.installed_variant)) {
    return item.installed_variant
  }
  const firstSupported = item.available_variants.find((v) => v.supported)
  return firstSupported?.variant ?? item.available_variants[0]?.variant ?? 'cpu'
}

function setSelectedVariant(componentId: string, variant: string): void {
  selectedVariants = { ...selectedVariants, [componentId]: variant }
}

function componentStatusMeta(item: WorkerComponentItem): { tone: 'healthy' | 'warning' | 'neutral'; label: string } {
  if (item.running) return { tone: 'healthy', label: m.workers_comp_status_running() }
  if (item.installed) return { tone: 'neutral', label: m.workers_comp_status_installed() }
  return { tone: 'neutral', label: m.workers_comp_status_not_installed() }
}

const locale = $derived(localeState.current)

function installActionLabel(item: WorkerComponentItem, variant: string): string {
  if (!item.installed) return m.workers_comp_action_install()
  if (item.installed_variant && item.installed_variant !== variant) return m.workers_comp_action_switch_variant()
  if (item.update_available) return m.workers_comp_action_upgrade()
  return m.workers_comp_action_reinstall()
}

async function runPreflight(item: WorkerComponentItem): Promise<void> {
  if (actionsDisabled || preflightingId) return
  const variant = resolveSelectedVariant(item)
  const variantOption = item.available_variants.find((v) => v.variant === variant)
  preflightingId = item.component_id
  try {
    const result = await admin.workers.components.preflight(worker.id, item.component_id, {
      variant,
      version: item.latest_version ?? undefined,
      required_disk_bytes: variantOption?.size_bytes ?? undefined,
    })
    preflightByComponent = { ...preflightByComponent, [item.component_id]: result }
    if (result.passed) {
      toast.success(m.workers_comp_preflight_passed_toast({ name: item.display_name }))
    } else {
      toast.warning(m.workers_comp_preflight_failed_toast({ name: item.display_name }))
    }
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    preflightingId = null
  }
}

async function triggerInstall(item: WorkerComponentItem): Promise<void> {
  if (actionsDisabled || installingId) return
  const variant = resolveSelectedVariant(item)
  installingId = item.component_id
  onDismissLiveJob?.(item.component_id)
  try {
    await admin.workers.components.install(worker.id, item.component_id, {
      variant,
      version: item.latest_version ?? undefined,
    })
    toast.success(
      m.workers_comp_install_started({ name: item.display_name, variant: formatAcceleratorBackend(variant) }),
    )
    await queryClient.invalidateQueries({ queryKey: ['worker-components', worker.id] })
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    installingId = null
  }
}

function askUninstall(item: WorkerComponentItem): void {
  if (actionsDisabled || uninstalling) return
  uninstallTarget = item
  uninstallConfirmOpen = true
}

async function executeUninstall(
  item: WorkerComponentItem,
  options: { force?: boolean; fromConflict?: boolean } = {},
): Promise<void> {
  if (uninstalling || conflictRetrying || conflictForcing) return
  if (options.force) conflictForcing = true
  else if (options.fromConflict) conflictRetrying = true
  else uninstalling = true

  try {
    await admin.workers.components.uninstall(worker.id, item.component_id, {
      force: Boolean(options.force),
      drain_mode: options.force ? 'force' : 'graceful',
    })
    toast.success(m.workers_comp_uninstall_started({ name: item.display_name }))
    uninstallConfirmOpen = false
    conflictOpen = false
    uninstallTarget = null
    conflictTarget = null
    conflictBlockers = []
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['worker-components', worker.id] }),
      queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
    ])
  } catch (error) {
    if (isResourceConflictError(error)) {
      uninstallConfirmOpen = false
      conflictTarget = item
      conflictBlockers = error.blockers
      conflictOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    uninstalling = false
    conflictRetrying = false
    conflictForcing = false
  }
}
</script>

<section
  id="worker-components"
  class="route-section"
  data-slot="worker-components-section"
  aria-labelledby="worker-components-heading">
  <div class="route-section-header">
    <h2 id="worker-components-heading" class="route-section-title">{m.workers_comp_section_title()}</h2>
    <Button
      type="button"
      variant="outline"
      size="sm"
      disabled={componentsQuery.isFetching}
      onclick={() => void componentsQuery.refetch()}>
      {#if componentsQuery.isFetching}
        <Spinner data-icon="inline-start" />
      {:else}
        <RefreshCwIcon data-icon="inline-start" />
      {/if}
      {m.common_refresh()}
    </Button>
  </div>

  {#if componentsQuery.isPending}
    <div class="flex flex-col gap-3 border-y py-4">
      <Skeleton class="h-6 w-56" />
      <Skeleton class="h-10 w-full" />
    </div>
  {:else if componentsQuery.isError}
    <RequestFailure
      title={m.workers_comp_load_failed()}
      message={localizeBackendErrorMessage(componentsQuery.error)}
      retry={() => componentsQuery.refetch()}
      retrying={componentsQuery.isFetching} />
  {:else}
    {#if componentsView?.upstream_degraded}
      <Alert.Root variant="warning" class="mb-4" data-slot="components-upstream-degraded">
        <TriangleAlertIcon />
        <Alert.Title>{m.workers_comp_upstream_degraded_title()}</Alert.Title>
        <Alert.Description>
          {m.workers_comp_upstream_degraded_desc()}
          {#if componentsView.upstream_error}
            <span class="mt-1 block font-technical text-xs text-muted-foreground">{componentsView.upstream_error}</span>
          {/if}
        </Alert.Description>
      </Alert.Root>
    {/if}

    {#if actionsDisabled}
      <p class="mb-3 text-xs text-muted-foreground">
        {isRevoked ? m.workers_comp_disabled_revoked() : m.workers_comp_disabled_offline()}
      </p>
    {/if}

    {#if components.length === 0}
      <div class="border-y py-6 text-sm text-muted-foreground">{m.workers_comp_empty()}</div>
    {:else}
      <div class="divide-y divide-border border-y">
        {#each components as item (item.component_id)}
          {@const selectedVariant = resolveSelectedVariant(item)}
          {@const selectedVariantOpt = item.available_variants.find((v) => v.variant === selectedVariant)}
          {@const statusMeta = componentStatusMeta(item)}
          {@const liveJob = liveJobs[item.component_id]}
          {@const isJobRunning = liveJob?.status === 'running' || Boolean(item.active_job_id)}
          {@const preflight = preflightByComponent[item.component_id]}
          {@const safeReleaseUrl = isSafeHttpUrl(item.latest_release_url)}
          {@const variantSegmentedOptions = item.available_variants.map((v): SegmentedControlOption<string> => ({
            value: v.variant,
            label: v.label,
            disabled: !v.supported,
          }))}

          <article class="flex flex-col gap-4 py-4" data-component-id={item.component_id}>
            <!-- Component identity + version + controls -->
            <div class="flex flex-col gap-4 lg:flex-row lg:items-start lg:justify-between">
              <div class="min-w-0 flex-1 space-y-1.5">
                <div class="flex flex-wrap items-center gap-2">
                  <h3 class="text-sm font-semibold text-foreground">{item.display_name}</h3>
                  <TechnicalValue value={item.component_id} class="text-muted-foreground" />
                  <StatusIndicator compact tone={statusMeta.tone} label={statusMeta.label} />
                  {#if item.update_available && item.latest_version}
                    <Badge variant="default" class="font-technical text-[11px]">
                      {m.workers_comp_update_available({ version: item.latest_version })}
                    </Badge>
                  {/if}
                </div>

                <dl class="flex flex-wrap items-center gap-x-5 gap-y-1 text-xs text-muted-foreground">
                  <div class="flex items-center gap-1.5">
                    <dt>{m.workers_comp_current_version()}</dt>
                    <dd class="font-technical text-foreground">
                      {#if item.installed && item.installed_version}
                        {item.installed_version}{item.installed_variant
                          ? ` · ${formatAcceleratorBackend(item.installed_variant)}`
                          : ''}
                      {:else}
                        —
                      {/if}
                    </dd>
                  </div>

                  {#if item.latest_version}
                    <div class="flex items-center gap-1.5">
                      <dt>{m.workers_comp_latest_version()}</dt>
                      <dd class="flex items-center gap-1 font-technical text-foreground">
                        <span>{item.latest_version}</span>
                        {#if safeReleaseUrl}
                          <a
                            href={safeReleaseUrl}
                            target="_blank"
                            rel="external noopener noreferrer"
                            referrerpolicy="no-referrer"
                            class="inline-flex items-center text-primary hover:underline"
                            aria-label={m.workers_comp_release_notes_aria({ version: item.latest_version })}>
                            <ArrowUpRightIcon class="size-3.5" />
                          </a>
                        {/if}
                      </dd>
                    </div>
                  {/if}

                  {#if item.abi_version}
                    <div class="flex items-center gap-1.5">
                      <dt>ABI</dt>
                      <dd class="font-technical text-foreground">{item.abi_version}</dd>
                    </div>
                  {/if}

                  {#if item.disk_bytes != null && item.disk_bytes > 0}
                    <div class="flex items-center gap-1.5">
                      <dt>{m.workers_models_col_disk()}</dt>
                      <dd class="font-technical text-foreground tabular-nums">{formatBytes(item.disk_bytes)}</dd>
                    </div>
                  {/if}
                </dl>
              </div>

              <!-- Variant selector + actions -->
              <div class="flex flex-wrap items-center gap-2">
                {#if item.available_variants.length > 0}
                  <div class="hidden sm:block">
                    <SegmentedControl
                      options={variantSegmentedOptions}
                      value={selectedVariant}
                      ariaLabel={m.workers_comp_variant_aria({ name: item.display_name })}
                      disabled={isJobRunning}
                      onValueChange={(val: string) => setSelectedVariant(item.component_id, val)} />
                  </div>
                  <div class="w-full sm:hidden">
                    <Select.Root
                      type="single"
                      value={selectedVariant}
                      disabled={isJobRunning}
                      onValueChange={(val: string) => setSelectedVariant(item.component_id, val)}>
                      <Select.Trigger
                        class="w-full"
                        aria-label={m.workers_comp_variant_aria({ name: item.display_name })}>
                        {selectedVariantOpt?.label ?? formatAcceleratorBackend(selectedVariant)}
                      </Select.Trigger>
                      <Select.Content>
                        {#each item.available_variants as opt (opt.variant)}
                          <Select.Item value={opt.variant} disabled={!opt.supported}>
                            {opt.label}{opt.size_bytes ? ` (${formatBytes(opt.size_bytes)})` : ''}
                          </Select.Item>
                        {/each}
                      </Select.Content>
                    </Select.Root>
                  </div>
                {/if}

                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={actionsDisabled || preflightingId === item.component_id}
                  onclick={() => void runPreflight(item)}>
                  {#if preflightingId === item.component_id}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <StethoscopeIcon data-icon="inline-start" />
                  {/if}
                  {preflight ? m.workers_comp_preflight_recheck() : m.workers_comp_preflight_action()}
                </Button>

                <Button
                  type="button"
                  size="sm"
                  disabled={actionsDisabled ||
                    isJobRunning ||
                    installingId === item.component_id ||
                    (selectedVariantOpt != null &&
                      (!selectedVariantOpt.supported || !selectedVariantOpt.download_available))}
                  onclick={() => void triggerInstall(item)}>
                  {#if installingId === item.component_id || isJobRunning}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <DownloadIcon data-icon="inline-start" />
                  {/if}
                  {installActionLabel(item, selectedVariant)}
                </Button>

                {#if item.installed}
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    class="text-destructive hover:text-destructive"
                    disabled={actionsDisabled || isJobRunning || uninstalling}
                    onclick={() => askUninstall(item)}>
                    <Trash2Icon data-icon="inline-start" />
                    {m.workers_comp_uninstall_action()}
                  </Button>
                {/if}
              </div>
            </div>

            {#if selectedVariantOpt?.size_bytes || selectedVariantOpt?.has_companion}
              <p class="font-technical text-xs text-muted-foreground tabular-nums">
                {selectedVariantOpt.label}
                {#if selectedVariantOpt.size_bytes}
                  · {formatBytes(selectedVariantOpt.size_bytes)}
                {/if}
                {#if selectedVariantOpt.has_companion}
                  · {m.workers_comp_includes_runtime_companion()}
                {/if}
              </p>
            {/if}

            <!-- Live SSE `component_job` progress / completion strip -->
            {#if liveJob}
              {@const pct = componentProgressPercent(liveJob.downloaded_bytes, liveJob.total_bytes)}
              <div
                data-slot="component-job-progress"
                class="flex flex-col gap-2 rounded-lg border border-border bg-card px-3.5 py-3">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex flex-wrap items-center gap-2">
                    <StatusIndicator
                      compact
                      tone={liveJob.status === 'failed'
                        ? 'error'
                        : liveJob.status === 'installed' || liveJob.status === 'uninstalled'
                          ? 'healthy'
                          : liveJob.status === 'cancelled'
                            ? 'neutral'
                            : 'healthy'}
                      label={componentStageLabel(liveJob.stage)} />
                    {#if liveJob.message}
                      <span class="text-xs text-muted-foreground">{liveJob.message}</span>
                    {/if}
                  </div>
                  <div class="flex items-center gap-2">
                    {#if liveJob.status === 'running' && (liveJob.downloaded_bytes > 0 || liveJob.total_bytes)}
                      <span class="font-technical text-xs text-muted-foreground tabular-nums">
                        {liveJob.total_bytes
                          ? `${formatBytes(liveJob.downloaded_bytes)} / ${formatBytes(liveJob.total_bytes)}${pct != null ? ` (${pct}%)` : ''}`
                          : formatBytes(liveJob.downloaded_bytes)}
                      </span>
                    {/if}
                    {#if liveJob.status !== 'running' && onDismissLiveJob}
                      <Button
                        type="button"
                        variant="ghost"
                        size="xs"
                        onclick={() => onDismissLiveJob?.(item.component_id)}>
                        {m.common_close()}
                      </Button>
                    {/if}
                  </div>
                </div>
                {#if liveJob.status === 'running'}
                  <Progress value={pct} max={100} aria-label={componentStageLabel(liveJob.stage)} />
                {/if}
                {#if liveJob.error_message}
                  <p class="text-xs text-destructive" role="alert">{liveJob.error_message}</p>
                {/if}
              </div>
            {/if}

            <!-- Clear, user-friendly Pre-install Environment Check -->
            {#if preflight}
              {@const report = buildPreflightReportSummary(preflight, locale)}
              {@const panelTone = !report.passed ? 'error' : report.warningCount > 0 ? 'warning' : 'ok'}
              <div
                data-slot="component-preflight-panel"
                class={[
                  'flex flex-col gap-3.5 rounded-xl border px-4 py-3.5',
                  panelTone === 'error'
                    ? 'border-destructive/35 bg-destructive/5'
                    : panelTone === 'warning'
                      ? 'border-warning/35 bg-warning/5'
                      : 'border-success/35 bg-success/5',
                ]}>
                <!-- Verdict header + summary counts + quick CTA -->
                <div class="flex flex-wrap items-start justify-between gap-3">
                  <div class="flex min-w-0 items-start gap-2.5">
                    {#if panelTone === 'error'}
                      <CircleXIcon class="mt-0.5 size-4 shrink-0 text-destructive" aria-hidden="true" />
                    {:else if panelTone === 'warning'}
                      <TriangleAlertIcon class="mt-0.5 size-4 shrink-0 text-warning" aria-hidden="true" />
                    {:else}
                      <CircleCheckIcon class="mt-0.5 size-4 shrink-0 text-success" aria-hidden="true" />
                    {/if}
                    <div class="min-w-0 space-y-1">
                      <p class="text-sm font-semibold text-foreground">{report.headline}</p>
                      <div class="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
                        {#if report.errorCount > 0}
                          <span class="font-medium text-destructive">
                            {m.workers_comp_preflight_count_error({ count: report.errorCount })}
                          </span>
                        {/if}
                        {#if report.warningCount > 0}
                          <span class="font-medium text-warning">
                            {m.workers_comp_preflight_count_warn({ count: report.warningCount })}
                          </span>
                        {/if}
                        {#if report.okCount > 0}
                          <span class="text-success">
                            {m.workers_comp_preflight_count_ok({ count: report.okCount })}
                          </span>
                        {/if}
                      </div>
                    </div>
                  </div>

                  <div class="flex flex-wrap items-center gap-2">
                    {#if report.recommendedVariant && report.recommendedVariant !== selectedVariant}
                      <Button
                        type="button"
                        variant="outline"
                        size="xs"
                        onclick={() => setSelectedVariant(item.component_id, report.recommendedVariant!)}>
                        {m.workers_comp_preflight_use_recommended({
                          variant:
                            report.recommendedVariantLabel ?? formatAcceleratorBackend(report.recommendedVariant),
                        })}
                      </Button>
                    {/if}
                    {#if report.passed && !actionsDisabled && !isJobRunning && installingId !== item.component_id && (selectedVariantOpt == null || selectedVariantOpt.supported)}
                      <Button type="button" size="xs" onclick={() => void triggerInstall(item)}>
                        <DownloadIcon data-icon="inline-start" />
                        {!item.installed
                          ? m.workers_comp_preflight_install_now()
                          : installActionLabel(item, selectedVariant)}
                      </Button>
                    {/if}
                  </div>
                </div>

                <!-- Key environment facts strip -->
                <dl
                  class="flex flex-wrap items-center gap-x-5 gap-y-1.5 rounded-lg border border-border/70 bg-background/80 px-3 py-2 text-xs">
                  <div class="flex items-center gap-1.5">
                    <dt class="text-muted-foreground">{m.workers_comp_preflight_platform_label()}</dt>
                    <dd class="font-medium text-foreground">{report.platformLabel}</dd>
                  </div>
                  <div class="flex items-center gap-1.5">
                    <dt class="text-muted-foreground">{m.workers_metric_disk_free()}</dt>
                    <dd class="font-medium text-foreground tabular-nums">{report.freeDiskLabel}</dd>
                  </div>
                  {#if report.detectedBackends.length > 0}
                    <div class="flex flex-wrap items-center gap-1.5">
                      <dt class="text-muted-foreground">{m.workers_comp_preflight_backends()}</dt>
                      <dd class="flex flex-wrap items-center gap-1">
                        {#each report.detectedBackends as backendLabel (backendLabel)}
                          <Badge variant="secondary" class="text-[11px]">{backendLabel}</Badge>
                        {/each}
                      </dd>
                    </div>
                  {/if}
                  {#if report.recommendedVariantLabel}
                    <div class="flex items-center gap-1.5">
                      <dt class="text-muted-foreground">{m.workers_comp_preflight_recommended_label()}</dt>
                      <dd class="font-medium text-foreground">{report.recommendedVariantLabel}</dd>
                    </div>
                  {/if}
                </dl>

                <!-- Human-readable check items (errors first, then warnings, then ok) -->
                {#if report.checks.length > 0}
                  <ul class="divide-y divide-border/70 rounded-lg border border-border/70 bg-background/90 px-3">
                    {#each report.checks as check (check.id)}
                      <li class="flex flex-col gap-1.5 py-2.5">
                        <div class="flex items-start gap-2.5">
                          {#if check.severity === 'error'}
                            <CircleXIcon class="mt-0.5 size-4 shrink-0 text-destructive" aria-hidden="true" />
                          {:else if check.severity === 'warning'}
                            <TriangleAlertIcon class="mt-0.5 size-4 shrink-0 text-warning" aria-hidden="true" />
                          {:else}
                            <CircleCheckIcon class="mt-0.5 size-4 shrink-0 text-success" aria-hidden="true" />
                          {/if}
                          <div class="min-w-0 flex-1 space-y-0.5">
                            <div class="flex flex-wrap items-center gap-2">
                              <span class="text-xs font-semibold text-foreground">{check.title}</span>
                              <Badge
                                variant={check.severity === 'error'
                                  ? 'destructive'
                                  : check.severity === 'warning'
                                    ? 'outline'
                                    : 'secondary'}
                                class="text-[10px] font-normal">
                                {check.severity === 'ok'
                                  ? m.workers_comp_preflight_sev_ok()
                                  : check.severity === 'warning'
                                    ? m.workers_comp_preflight_sev_warning()
                                    : m.workers_comp_preflight_sev_error()}
                              </Badge>
                            </div>
                            <p class="text-xs leading-relaxed text-muted-foreground">{check.summary}</p>
                            {#if check.remediation}
                              <p
                                class={[
                                  'mt-1.5 rounded-md border px-2.5 py-1.5 text-xs leading-relaxed',
                                  check.severity === 'error'
                                    ? 'border-destructive/30 bg-destructive/5 text-foreground'
                                    : 'border-warning/30 bg-warning/5 text-foreground',
                                ]}>
                                <span class="font-medium">{m.workers_comp_preflight_remediation()}</span>
                                {check.remediation}
                              </p>
                            {/if}
                          </div>
                        </div>
                      </li>
                    {/each}
                  </ul>
                {/if}

                <!-- Collapsible raw diagnostic details for ops/troubleshooting -->
                {#if report.checks.length > 0}
                  <details class="group text-xs text-muted-foreground">
                    <summary
                      class="inline-flex cursor-pointer list-none items-center gap-1 select-none hover:text-foreground">
                      <ChevronDownIcon
                        class="size-3.5 transition-transform duration-150 group-open:rotate-180"
                        aria-hidden="true" />
                      <span>{m.workers_comp_preflight_tech_details()}</span>
                    </summary>
                    <ul
                      class="mt-2 space-y-1 rounded-md border border-border/70 bg-background/70 p-2.5 font-technical text-[11px]">
                      {#each report.checks as check (`raw:${check.id}`)}
                        <li class="break-words">
                          <span class="mr-1 font-medium text-foreground">
                            [{check.technicalCode}]
                          </span>{check.rawMessage}
                          {#if check.rawRemediation}
                            <span class="block pl-3 text-muted-foreground">→ {check.rawRemediation}</span>
                          {/if}
                        </li>
                      {/each}
                    </ul>
                  </details>
                {/if}
              </div>
            {/if}
          </article>
        {/each}
      </div>
    {/if}

    {#if showMacOsMixedUseGuidance}
      <div
        data-slot="macos-mixed-use-guidance"
        class="mt-4 flex flex-col gap-3 rounded-lg border border-border bg-card/70 px-4 py-3 sm:flex-row sm:items-center sm:justify-between">
        <div class="flex min-w-0 items-start gap-2.5">
          <InfoIcon class="mt-0.5 size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
          <div class="min-w-0 space-y-0.5">
            <p class="text-sm font-medium text-foreground">{m.workers_macos_mixed_use_title()}</p>
            <p class="text-xs leading-relaxed text-muted-foreground">{m.workers_macos_mixed_use_desc()}</p>
          </div>
        </div>
        <Button variant="outline" size="sm" href={addRemoteWorkerHref} class="shrink-0 self-start sm:self-center">
          <PlusIcon data-icon="inline-start" />
          {m.workers_add_remote()}
        </Button>
      </div>
    {/if}
  {/if}
</section>

<!-- Uninstall Component Confirmation -->
<AlertDialog.Root
  open={uninstallConfirmOpen}
  onOpenChange={(nextOpen: boolean) => {
    if (!uninstalling) uninstallConfirmOpen = nextOpen
  }}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.workers_comp_uninstall_confirm_title({ name: uninstallTarget?.display_name ?? '' })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {m.workers_comp_uninstall_confirm_desc({ name: uninstallTarget?.display_name ?? '' })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel disabled={uninstalling}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={uninstalling || !uninstallTarget}
        onclick={() => uninstallTarget && void executeUninstall(uninstallTarget)}>
        {#if uninstalling}<Spinner data-icon="inline-start" />{/if}
        {m.workers_comp_uninstall_action()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<!-- Shared ResourceConflictDialog on 409 resource_in_use (with Force Drain & Uninstall option) -->
<ResourceConflictDialog
  bind:open={conflictOpen}
  title={m.workers_comp_uninstall_conflict_title({ name: conflictTarget?.display_name ?? '' })}
  description={m.workers_comp_uninstall_conflict_desc()}
  blockers={conflictBlockers}
  retrying={conflictRetrying}
  onRetry={conflictTarget ? () => executeUninstall(conflictTarget!, { fromConflict: true }) : undefined}
  forcing={conflictForcing}
  forceLabel={m.workers_comp_uninstall_force_action()}
  onForce={conflictTarget ? () => executeUninstall(conflictTarget!, { force: true, fromConflict: true }) : undefined} />
