<script lang="ts">
import { needsVerification } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import CheckIcon from '@lucide/svelte/icons/check'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import CircleCheckIcon from '@lucide/svelte/icons/circle-check'
import CircleXIcon from '@lucide/svelte/icons/circle-x'
import CopyIcon from '@lucide/svelte/icons/copy'
import DownloadIcon from '@lucide/svelte/icons/download'
import InfoIcon from '@lucide/svelte/icons/info'
import PlusIcon from '@lucide/svelte/icons/plus'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import StethoscopeIcon from '@lucide/svelte/icons/stethoscope'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import XIcon from '@lucide/svelte/icons/x'
import { onDestroy } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'

import {
  admin,
  isResourceConflictError,
  runWorkerWrite,
  workerWriteGuard,
  workerSwitchPending,
} from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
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
  downloadProgressPercent,
  componentStageLabel,
  formatComponentJobMessage,
  type LiveComponentJobState,
} from '#lib/worker-models-workspace.js'
import {
  buildPreflightReportSummary,
  formatRawPreflightDiagnostics,
  resolveWorkerComponentPresentation,
  tokenizePreflightText,
} from '#lib/worker-preflight.js'
import { formatAcceleratorBackend } from '#lib/workers.js'
import { supportsTextRetrieval, textErrorHint } from '#lib/worker-text.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'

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
const componentsLocked = workerWriteGuard(queryClient, 'worker-components')
const verifying = $derived(componentsLocked(worker.id) || workerSwitchPending(queryClient, worker.id))
const actionsDisabled = $derived(!isOnline || isRevoked || verifying)
const controller = new AbortController()
const preflights = new SvelteMap<string, symbol>()

const componentsQuery = createQuery(() => ({
  queryKey: ['worker-components', worker.id],
  queryFn: ({ queryKey: [, id], signal }) => admin.workers.components.list(id, signal),
}))

const componentsView = $derived(componentsQuery.data)
const components = $derived(componentsView?.components ?? [])
const showMacOsMixedUseGuidance = $derived(
  isMacOsManagedSidecar(worker) && (hasBrowserCapability ?? hasBrowserCapabilitySignal({ components })),
)
const addRemoteWorkerHref = `${resolve('admin/workers')}?create=remote`

// Per-component UI state (variant selection, preflight report, pending flags)
let selectedVariants = $state<Record<string, string>>({})
let preflightByComponent = $state.raw<Record<string, { key: string; result: ComponentPreflightResult }>>({})
let installingId = $state<string | null>(null)
let copiedKey = $state<string | null>(null)
let copiedTimer: ReturnType<typeof setTimeout> | undefined
let disposed = false

onDestroy(() => {
  disposed = true
  controller.abort()
  clearTimeout(copiedTimer)
})

function dismissPreflight(componentId: string): void {
  const next = { ...preflightByComponent }
  delete next[componentId]
  preflightByComponent = next
}

async function copyDiagnosticText(key: string, text: string, event: MouseEvent): Promise<void> {
  const trigger = event.currentTarget instanceof HTMLElement ? event.currentTarget : document.body
  try {
    await copyText(text, trigger)
    if (disposed) return
    copiedKey = key
    clearTimeout(copiedTimer)
    copiedTimer = setTimeout(() => {
      if (!disposed && copiedKey === key) copiedKey = null
    }, 1500)
    toast.success(m.common_copied_clipboard())
  } catch {
    if (disposed) return
    toast.error(m.common_not_copy_clipboard())
  }
}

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
  if (!variant) return
  preflights.delete(componentId)
  dismissPreflight(componentId)
  selectedVariants = { ...selectedVariants, [componentId]: variant }
}

function preflightKey(item: WorkerComponentItem): string {
  return JSON.stringify([
    worker.id,
    worker.runtime_id,
    item.latest_version,
    item.installed_version,
    resolveSelectedVariant(item),
  ])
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
  if (actionsDisabled || preflights.has(item.component_id) || jobRunning(item)) return
  const targetId = worker.id
  const generation = Symbol()
  const variant = resolveSelectedVariant(item)
  const variantOption = item.available_variants.find((v) => v.variant === variant)
  const displayTitle = resolveWorkerComponentPresentation(item, locale).title
  const key = preflightKey(item)
  dismissPreflight(item.component_id)
  preflights.set(item.component_id, generation)
  try {
    const result = await admin.workers.components.preflight(
      targetId,
      item.component_id,
      {
        variant,
        version: item.latest_version ?? undefined,
        required_disk_bytes: variantOption?.size_bytes ?? undefined,
      },
      controller.signal,
    )
    const current = components.find((component) => component.component_id === item.component_id)
    if (
      disposed ||
      generation !== preflights.get(item.component_id) ||
      worker.id !== targetId ||
      !current ||
      key !== preflightKey(current)
    )
      return
    preflightByComponent = { ...preflightByComponent, [item.component_id]: { key, result } }
    if (result.passed) {
      toast.success(m.workers_comp_preflight_passed_toast({ name: displayTitle }))
    } else {
      toast.warning(m.workers_comp_preflight_failed_toast({ name: displayTitle }))
    }
  } catch (error) {
    if (!disposed && generation === preflights.get(item.component_id) && worker.id === targetId)
      toast.error(localizeBackendErrorMessage(error))
  } finally {
    if (preflights.get(item.component_id) === generation) preflights.delete(item.component_id)
  }
}

async function triggerInstall(item: WorkerComponentItem): Promise<void> {
  const current = components.find((row) => row.component_id === item.component_id)
  if (
    actionsDisabled ||
    installingId ||
    !current ||
    jobRunning(current) ||
    preflights.has(item.component_id) ||
    preflightKey(current) !== preflightKey(item)
  )
    return
  const targetId = worker.id
  const variant = resolveSelectedVariant(item)
  const displayTitle = resolveWorkerComponentPresentation(item, locale).title
  installingId = item.component_id
  onDismissLiveJob?.(item.component_id)
  try {
    const verification = await runWorkerWrite(queryClient, 'worker-components', targetId, () =>
      admin.workers.components.install(
        targetId,
        item.component_id,
        { variant, version: item.latest_version ?? undefined },
        controller.signal,
      ),
    )
    if (disposed || targetId !== worker.id || !verification) return
    dismissPreflight(item.component_id)
    toast.success(m.workers_comp_install_started({ name: displayTitle, variant: formatAcceleratorBackend(variant) }))
  } catch (error) {
    if (disposed || worker.id !== targetId) return
    // 安装时的二次预检失败，旧的通过报告不再有效；只通过显式预检读取完整诊断。
    if (
      needsVerification(error) ||
      (error && typeof error === 'object' && 'code' in error && error.code === 'component_preflight_failed')
    )
      dismissPreflight(item.component_id)
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    installingId = null
  }
}

function jobRunning(item: WorkerComponentItem) {
  return Boolean(item.active_job_id) || liveJobs[item.component_id]?.status === 'running'
}

function setUninstallConfirmOpen(open: boolean) {
  uninstallConfirmOpen = open
  if (!open) uninstallTarget = null
}

function setConflictOpen(open: boolean) {
  conflictOpen = open
  if (!open) {
    conflictTarget = null
    conflictBlockers = []
  }
}

function clearUninstallIntent() {
  setUninstallConfirmOpen(false)
  setConflictOpen(false)
}

// 终帧可能来自其他客户端；旧确认和预检不能用于变更后的组件。
export function componentFinished(componentId: string) {
  if (uninstallTarget?.component_id === componentId || conflictTarget?.component_id === componentId) {
    clearUninstallIntent()
  }
  preflights.delete(componentId)
  if (preflightByComponent[componentId]) dismissPreflight(componentId)
}

function askUninstall(item: WorkerComponentItem): void {
  if (actionsDisabled || uninstalling || jobRunning(item) || !item.installed) return
  clearUninstallIntent()
  uninstallTarget = item
  uninstallConfirmOpen = true
}

async function executeUninstall(
  item: WorkerComponentItem,
  options: { force?: boolean; fromConflict?: boolean } = {},
): Promise<void> {
  if (actionsDisabled || uninstalling || conflictRetrying || conflictForcing) return
  const current = components.find((row) => row.component_id === item.component_id)
  if (
    !current?.installed ||
    jobRunning(current) ||
    current.installed_version !== item.installed_version ||
    current.installed_variant !== item.installed_variant
  ) {
    clearUninstallIntent()
    return
  }
  const targetId = worker.id
  if (options.force) conflictForcing = true
  else if (options.fromConflict) conflictRetrying = true
  else uninstalling = true

  const displayTitle = resolveWorkerComponentPresentation(item, locale).title
  try {
    const verification = await runWorkerWrite(queryClient, 'worker-components', targetId, () =>
      admin.workers.components.uninstall(
        targetId,
        item.component_id,
        { force: Boolean(options.force), drain_mode: options.force ? 'force' : 'graceful' },
        controller.signal,
      ),
    )
    if (disposed || worker.id !== targetId || !verification) return
    dismissPreflight(item.component_id)
    toast.success(m.workers_comp_uninstall_started({ name: displayTitle }))
    clearUninstallIntent()
    await queryClient.invalidateQueries({ queryKey: ['worker', targetId] })
  } catch (error) {
    if (disposed || worker.id !== targetId) return
    if (needsVerification(error)) {
      clearUninstallIntent()
      dismissPreflight(item.component_id)
      toast.error(localizeBackendErrorMessage(error))
    } else if (isResourceConflictError(error)) {
      // 请求在途时若已收到终帧，迟到的 409 不得恢复强制卸载入口。
      if ((options.fromConflict ? conflictTarget : uninstallTarget)?.component_id !== item.component_id) return
      setUninstallConfirmOpen(false)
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

{#snippet preflightText(text: string)}
  {#each tokenizePreflightText(text) as segment, idx (idx)}
    {#if segment.kind === 'code'}
      <code
        class="inline rounded bg-muted/75 px-1 py-px font-technical text-[11px] text-foreground [overflow-wrap:anywhere]">
        {segment.text}
      </code>
    {:else}
      {segment.text}
    {/if}
  {/each}
{/snippet}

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

    {#if !isOnline || isRevoked}
      <p class="mb-3 text-xs text-muted-foreground">
        {isRevoked ? m.workers_comp_disabled_revoked() : m.workers_comp_disabled_offline()}
      </p>
    {/if}

    {#if components.length === 0}
      <div class="border-y py-6 text-sm text-muted-foreground">{m.workers_comp_empty()}</div>
    {:else}
      <div class="divide-y divide-border border-y">
        {#each components as item (item.component_id)}
          {@const presentation = resolveWorkerComponentPresentation(item, locale)}
          {@const selectedVariant = resolveSelectedVariant(item)}
          {@const selectedVariantOpt = item.available_variants.find((v) => v.variant === selectedVariant)}
          {@const statusMeta = componentStatusMeta(item)}
          {@const liveJob = liveJobs[item.component_id]}
          {@const isJobRunning = jobRunning(item)}
          {@const isText = item.component_id === 'engine-llama'}
          {@const unsupported = isText && !supportsTextRetrieval(worker)}
          {@const checked = preflightByComponent[item.component_id]}
          {@const preflight = checked?.key === preflightKey(item) ? checked.result : null}
          {@const safeReleaseUrl = isSafeHttpUrl(item.latest_release_url)}
          {@const variantSegmentedOptions = item.available_variants.map((v): SegmentedControlOption<string> => ({
            value: v.variant,
            label: v.label,
            disabled: !v.supported,
          }))}

          <article class="flex flex-col gap-3 py-4" data-component-id={item.component_id}>
            <!-- Component identity + plain-language description + controls -->
            <div class="flex flex-col gap-3 lg:flex-row lg:items-start lg:justify-between">
              <div class="min-w-0 flex-1 space-y-1">
                <div class="flex flex-wrap items-center gap-2">
                  <h3 class="text-sm font-semibold text-foreground">{presentation.title}</h3>
                  {#if item.engine_id}
                    <span class="font-technical text-xs text-muted-foreground">{item.engine_id}</span>
                  {/if}
                  <StatusIndicator compact tone={statusMeta.tone} label={statusMeta.label} />
                  {#if item.update_available && item.latest_version}
                    <span
                      class="rounded-sm bg-brand/10 px-1.5 py-0.5 font-technical text-[11px] font-medium leading-none text-brand">
                      {m.workers_comp_update_available({ version: item.latest_version })}
                    </span>
                  {/if}
                </div>

                {#if presentation.description}
                  <p class="text-xs text-muted-foreground">{presentation.description}</p>
                {/if}
                {#if unsupported}
                  <p class="text-xs text-warning">{m.workers_text_unsupported()}</p>
                {:else if isText && !selectedVariantOpt && !componentsView?.upstream_degraded}
                  <p class="text-xs text-warning">{m.workers_comp_preflight_check_llama_fix()}</p>
                {/if}

                <dl class="flex flex-wrap items-center gap-x-5 gap-y-1 pt-0.5 text-xs text-muted-foreground">
                  <div class="flex items-center gap-1.5">
                    <dt>{m.workers_comp_current_version()}</dt>
                    <dd class="flex items-center gap-1 font-technical text-foreground">
                      {#if item.installed && item.installed_version}
                        <span>
                          {item.installed_version}{item.installed_variant
                            ? ` · ${formatAcceleratorBackend(item.installed_variant)}`
                            : ''}
                        </span>
                        {#if !item.update_available && safeReleaseUrl && item.latest_version}
                          <a
                            href={safeReleaseUrl}
                            target="_blank"
                            rel="external noopener noreferrer"
                            referrerpolicy="no-referrer"
                            class="inline-flex items-center text-muted-foreground transition-colors hover:text-brand"
                            aria-label={m.workers_comp_release_notes_aria({ version: item.latest_version })}>
                            <ArrowUpRightIcon class="size-3.5" />
                          </a>
                        {/if}
                      {:else}
                        —
                      {/if}
                    </dd>
                  </div>

                  {#if item.latest_version && (!item.installed || item.update_available)}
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
                            class="inline-flex items-center text-brand hover:underline"
                            aria-label={m.workers_comp_release_notes_aria({ version: item.latest_version })}>
                            <ArrowUpRightIcon class="size-3.5" />
                          </a>
                        {/if}
                      </dd>
                    </div>
                  {/if}

                  {#if item.disk_bytes != null && item.disk_bytes > 0}
                    <div class="flex items-center gap-1.5">
                      <dt>{m.workers_models_col_disk()}</dt>
                      <dd class="font-technical text-foreground tabular-nums">{formatBytes(item.disk_bytes)}</dd>
                    </div>
                  {/if}

                  {#if selectedVariantOpt?.size_bytes || selectedVariantOpt?.has_companion}
                    <div class="flex items-center gap-1.5">
                      <dt>{m.workers_comp_package_label()}</dt>
                      <dd class="font-technical text-foreground tabular-nums">
                        {[
                          selectedVariantOpt.label,
                          selectedVariantOpt.size_bytes ? formatBytes(selectedVariantOpt.size_bytes) : null,
                          selectedVariantOpt.has_companion ? m.workers_comp_includes_runtime_companion() : null,
                        ]
                          .filter(Boolean)
                          .join(' · ')}
                      </dd>
                    </div>
                  {/if}

                  <div class="flex items-center">
                    <Tooltip.Root delayDuration={0}>
                      <Tooltip.Trigger
                        type="button"
                        class="inline-flex items-center gap-1 text-muted-foreground/75 transition-colors duration-[140ms] hover:text-foreground focus-visible:text-foreground">
                        <InfoIcon class="size-3.5" aria-hidden="true" />
                        <span>{m.workers_comp_tech_info()}</span>
                      </Tooltip.Trigger>
                      <Tooltip.Content side="bottom" align="start" class="p-2.5">
                        <dl class="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-xs">
                          <dt class="opacity-70">{m.workers_comp_id_label()}</dt>
                          <dd class="font-technical">{item.component_id}</dd>
                          {#if presentation.engineName}
                            <dt class="opacity-70">{m.workers_comp_engine_label()}</dt>
                            <dd class="font-technical">{presentation.engineName}</dd>
                          {/if}
                          {#if item.abi_version}
                            <dt class="opacity-70">ABI</dt>
                            <dd class="font-technical">{item.abi_version}</dd>
                          {/if}
                          {#if item.latest_version}
                            <dt class="opacity-70">{m.workers_comp_latest_version()}</dt>
                            <dd class="font-technical">{item.latest_version}</dd>
                          {/if}
                        </dl>
                      </Tooltip.Content>
                    </Tooltip.Root>
                  </div>
                </dl>
              </div>

              <!-- Variant selector + actions -->
              <div class="flex flex-wrap items-center gap-2">
                {#if item.available_variants.length > 0}
                  <div class="hidden sm:block">
                    <SegmentedControl
                      options={variantSegmentedOptions}
                      value={selectedVariant}
                      ariaLabel={m.workers_comp_variant_aria({ name: presentation.title })}
                      disabled={isJobRunning || preflights.has(item.component_id) || installingId === item.component_id}
                      onValueChange={(val: string) => setSelectedVariant(item.component_id, val)} />
                  </div>
                  <div class="w-full sm:hidden">
                    <Select.Root
                      type="single"
                      value={selectedVariant}
                      disabled={isJobRunning || preflights.has(item.component_id) || installingId === item.component_id}
                      onValueChange={(val: string) => setSelectedVariant(item.component_id, val)}>
                      <Select.Trigger
                        class="w-full"
                        aria-label={m.workers_comp_variant_aria({ name: presentation.title })}>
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
                  disabled={actionsDisabled ||
                    preflights.has(item.component_id) ||
                    isJobRunning ||
                    unsupported ||
                    (isText && !selectedVariantOpt)}
                  onclick={() => void runPreflight(item)}>
                  {#if preflights.has(item.component_id)}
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
                    !!installingId ||
                    preflights.has(item.component_id) ||
                    (isText && (unsupported || !selectedVariantOpt || !preflight?.passed)) ||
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

            <!-- Live SSE `component_job` progress / completion strip -->
            {#if liveJob}
              {@const pct = downloadProgressPercent(liveJob.downloaded_bytes, liveJob.total_bytes)}
              {@const localizedJobMessage = formatComponentJobMessage(liveJob.message, liveJob.status, locale)}
              <div
                data-slot="component-job-progress"
                class={[
                  'mt-1 ml-0.5 flex flex-col gap-2 border-l-2 py-0.5 pl-4',
                  liveJob.status === 'failed'
                    ? 'border-destructive'
                    : liveJob.status === 'installed' || liveJob.status === 'uninstalled'
                      ? 'border-success'
                      : liveJob.status === 'cancelled'
                        ? 'border-border'
                        : 'border-brand',
                ]}>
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
                      label={componentStageLabel(liveJob.stage, locale)} />
                    {#if localizedJobMessage}
                      <span class="text-xs text-muted-foreground">{localizedJobMessage}</span>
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
                {#if liveJob.error_message || liveJob.rolled_back}
                  <p class="text-xs text-destructive wrap-anywhere" role="alert">
                    {#if liveJob.rolled_back}
                      {m.workers_comp_rollback()}
                    {:else if isText}
                      {textErrorHint(liveJob.error_code) ?? m.workers_text_engine_failed()}
                    {/if}
                    {liveJob.error_message ?? ''}
                  </p>
                {/if}
              </div>
            {/if}

            <!-- Pre-install Environment Check Report (flat inline diagnostics, exception-first) -->
            {#if preflight}
              {@const report = buildPreflightReportSummary(preflight, locale)}
              {@const panelTone = !report.passed ? 'error' : report.warningCount > 0 ? 'warning' : 'ok'}
              {@const attentionChecks = report.checks.filter((check) => check.severity !== 'ok')}
              {@const okChecks = report.checks.filter((check) => check.severity === 'ok')}
              {@const rawCopyKey = `raw:${item.component_id}`}
              {@const envMetaParts = [
                report.platformLabel,
                report.freeDiskLabel,
                report.detectedBackends.length > 0 ? report.detectedBackends.join(' / ') : null,
                report.recommendedVariantLabel
                  ? `${m.workers_comp_preflight_recommended_label()} ${report.recommendedVariantLabel}`
                  : null,
              ].filter((part): part is string => Boolean(part))}

              <div
                data-slot="component-preflight-panel"
                class={[
                  '@container/preflight mt-1 ml-0.5 border-l-2 py-0.5 pl-4',
                  panelTone === 'error'
                    ? 'border-destructive'
                    : panelTone === 'warning'
                      ? 'border-warning'
                      : 'border-success',
                ]}>
                <!-- Verdict header row -->
                <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
                  <div class="flex min-w-0 flex-wrap items-center gap-2">
                    {#if panelTone === 'error'}
                      <CircleXIcon class="size-4 shrink-0 text-destructive" aria-hidden="true" />
                    {:else if panelTone === 'warning'}
                      <TriangleAlertIcon class="size-4 shrink-0 text-warning" aria-hidden="true" />
                    {:else}
                      <CircleCheckIcon class="size-4 shrink-0 text-success" aria-hidden="true" />
                    {/if}
                    <p class="text-[13px] font-medium text-foreground text-balance">{report.headline}</p>
                    {#if report.errorCount > 0 && report.warningCount > 0}
                      <span class="text-xs text-muted-foreground tabular-nums">
                        · {m.workers_comp_preflight_count_warn({ count: report.warningCount })}
                      </span>
                    {/if}
                  </div>

                  <div class="flex flex-wrap items-center gap-1.5">
                    {#if report.recommendedVariant && report.recommendedVariant !== selectedVariant && item.available_variants.some((v) => v.variant === report.recommendedVariant && v.supported && v.download_available)}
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
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon-xs"
                      class="text-muted-foreground hover:text-foreground"
                      aria-label={m.common_close()}
                      onclick={() => dismissPreflight(item.component_id)}>
                      <XIcon />
                    </Button>
                  </div>
                </div>

                <!-- Exception-first: show actionable error / warning items directly without card boxes -->
                {#if attentionChecks.length > 0}
                  <ul class="mt-2.5 divide-y divide-border/50">
                    {#each attentionChecks as check, checkIdx (check.id)}
                      {@const guide = check.technicalCode === 'audio_runtime_deps' && check.remediationSteps.length > 0}
                      {@const cmdCopyKey = `cmd:${item.component_id}:${check.id}`}
                      <li class={checkIdx === 0 ? 'pb-2.5' : 'py-2.5'}>
                        <div class="flex flex-wrap items-center gap-2">
                          <span class="text-[13px] font-medium text-foreground">{check.title}</span>
                          <span
                            class={[
                              'rounded-sm px-1.5 py-0.5 text-[11px] font-medium leading-none',
                              check.severity === 'error'
                                ? 'bg-destructive/10 text-destructive'
                                : 'bg-warning/10 text-warning',
                            ]}>
                            {check.severity === 'warning'
                              ? m.workers_comp_preflight_sev_warning()
                              : m.workers_comp_preflight_sev_error()}
                          </span>
                        </div>
                        {#if !guide}
                          <p class="mt-1 max-w-3xl text-xs leading-relaxed text-muted-foreground">
                            {@render preflightText(check.summary)}
                          </p>
                        {/if}
                        {#if check.remediationSteps.length > 0}
                          <div class="mt-2 max-w-3xl space-y-1">
                            <div class="flex items-center gap-2">
                              <span
                                class={[
                                  'text-[11px] font-medium',
                                  check.severity === 'error' ? 'text-destructive' : 'text-warning',
                                ]}>
                                {guide
                                  ? m.workers_comp_preflight_install_guide_summary()
                                  : m.workers_comp_preflight_remediation()}
                              </span>
                              {#if check.remediationCommand}
                                <Button
                                  type="button"
                                  variant="ghost"
                                  size="xs"
                                  class={[
                                    'h-5 px-1.5 text-[11px]',
                                    copiedKey === cmdCopyKey ? 'text-signal' : 'text-muted-foreground',
                                  ]}
                                  onclick={(event: MouseEvent) =>
                                    void copyDiagnosticText(cmdCopyKey, check.remediationCommand!, event)}>
                                  {#if copiedKey === cmdCopyKey}
                                    <CheckIcon data-icon="inline-start" class="size-3" />
                                    {m.common_copied()}
                                  {:else}
                                    <CopyIcon data-icon="inline-start" class="size-3" />
                                    {m.workers_enrollment_copy_command()}
                                  {/if}
                                </Button>
                              {/if}
                            </div>
                            {#if guide}
                              <details class="text-xs text-muted-foreground">
                                <summary class="cursor-pointer">
                                  {m.workers_comp_preflight_install_guide_toggle()}
                                </summary>
                                <p class="mt-1 leading-relaxed">{@render preflightText(check.summary)}</p>
                                {@render steps()}
                              </details>
                            {:else}
                              {@render steps()}
                            {/if}
                            {#snippet steps()}
                              {#if check.remediationSteps.length === 1}
                                <p class="text-xs leading-6 text-foreground/90">
                                  {@render preflightText(check.remediationSteps[0])}
                                </p>
                              {:else}
                                <ul class="list-disc space-y-1 pl-4 text-xs leading-6 text-foreground/90">
                                  {#each check.remediationSteps as step (step)}
                                    <li>{@render preflightText(step)}</li>
                                  {/each}
                                </ul>
                              {/if}
                            {/snippet}
                          </div>
                        {/if}
                      </li>
                    {/each}
                  </ul>
                {/if}

                <!-- Calm progressive disclosure for passed checks, environment telemetry, and raw diagnostics -->
                {#if report.checks.length > 0}
                  <div class="mt-2 flex flex-col gap-1.5 border-t border-border/50 pt-2 text-xs text-muted-foreground">
                    {#if okChecks.length > 0}
                      <details class="group">
                        <summary
                          class="flex cursor-pointer list-none flex-wrap items-center gap-x-2 gap-y-1 py-0.5 transition-colors duration-[140ms] select-none hover:text-foreground">
                          <span class="inline-flex items-center gap-1.5 font-medium text-foreground/80">
                            <ChevronDownIcon
                              class="size-3.5 text-muted-foreground transition-transform duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] group-open:rotate-180"
                              aria-hidden="true" />
                            <span>
                              {attentionChecks.length === 0
                                ? m.workers_comp_preflight_view_all_checks({ count: okChecks.length })
                                : m.workers_comp_preflight_passed_summary({ count: okChecks.length })}
                            </span>
                          </span>
                          {#if envMetaParts.length > 0}
                            <span class="font-technical text-[11px] text-muted-foreground tabular-nums">
                              · {envMetaParts.join(' · ')}
                            </span>
                          {/if}
                        </summary>
                        <ul class="mt-1.5 divide-y divide-border/40 pl-5">
                          {#each okChecks as check (check.id)}
                            <li
                              class="grid grid-cols-1 gap-x-4 gap-y-0.5 py-1.5 @min-[42rem]/preflight:grid-cols-[minmax(9rem,12rem)_minmax(0,1fr)] @min-[42rem]/preflight:items-baseline">
                              <div class="flex min-w-0 items-center gap-1.5">
                                <CircleCheckIcon class="size-3.5 shrink-0 text-success/80" aria-hidden="true" />
                                <span class="font-medium text-foreground/85">{check.title}</span>
                                <span class="sr-only">{m.workers_comp_preflight_sev_ok()}</span>
                              </div>
                              <p class="min-w-0 leading-relaxed text-muted-foreground @max-[42rem]/preflight:pl-5">
                                {@render preflightText(check.summary)}
                              </p>
                            </li>
                          {/each}
                        </ul>
                      </details>
                    {:else if envMetaParts.length > 0}
                      <p class="font-technical text-[11px] text-muted-foreground tabular-nums">
                        {envMetaParts.join(' · ')}
                      </p>
                    {/if}

                    <details class="group">
                      <summary
                        class="flex cursor-pointer list-none items-center gap-1.5 py-0.5 text-muted-foreground/80 transition-colors duration-[140ms] select-none hover:text-foreground">
                        <ChevronDownIcon
                          class="size-3.5 transition-transform duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] group-open:rotate-180"
                          aria-hidden="true" />
                        <span>{m.workers_comp_preflight_raw_details()}</span>
                        <span class="font-technical text-[11px] text-muted-foreground/70 tabular-nums">
                          ({report.checks.length})
                        </span>
                      </summary>
                      <div class="mt-1.5 pl-5">
                        <div class="mb-1 flex items-center justify-between gap-2">
                          <span class="font-technical text-[11px] text-muted-foreground">
                            {item.component_id} · {selectedVariant}
                          </span>
                          <Button
                            type="button"
                            variant="ghost"
                            size="xs"
                            class={[
                              'h-5 px-1.5 text-[11px]',
                              copiedKey === rawCopyKey ? 'text-signal' : 'text-muted-foreground',
                            ]}
                            onclick={(event: MouseEvent) =>
                              void copyDiagnosticText(rawCopyKey, formatRawPreflightDiagnostics(report.checks), event)}>
                            {#if copiedKey === rawCopyKey}
                              <CheckIcon data-icon="inline-start" class="size-3" />
                              {m.common_copied()}
                            {:else}
                              <CopyIcon data-icon="inline-start" class="size-3" />
                              {m.common_copy()}
                            {/if}
                          </Button>
                        </div>
                        <ul class="divide-y divide-border/40 font-technical text-[11px] leading-relaxed">
                          {#each report.checks as check (`raw:${check.id}`)}
                            <li
                              class="grid grid-cols-1 gap-x-4 gap-y-0.5 py-1.5 @min-[46rem]/preflight:grid-cols-[12rem_minmax(0,1fr)]">
                              <span
                                class={[
                                  'font-medium',
                                  check.severity === 'error'
                                    ? 'text-destructive'
                                    : check.severity === 'warning'
                                      ? 'text-warning'
                                      : 'text-muted-foreground',
                                ]}>
                                {check.technicalCode}
                              </span>
                              <div class="min-w-0 break-words text-foreground/85">
                                <p>{check.rawMessage}</p>
                                {#if check.rawRemediation}
                                  <p class="mt-0.5 text-muted-foreground">→ {check.rawRemediation}</p>
                                {/if}
                              </div>
                            </li>
                          {/each}
                        </ul>
                      </div>
                    </details>
                  </div>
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
<AlertDialog.Root bind:open={() => uninstallConfirmOpen, setUninstallConfirmOpen} pending={uninstalling}>
  {@const uninstallTitle = uninstallTarget ? resolveWorkerComponentPresentation(uninstallTarget, locale).title : ''}
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.workers_comp_uninstall_confirm_title({ name: uninstallTitle })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {m.workers_comp_uninstall_confirm_desc({ name: uninstallTitle })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={!uninstallTarget || actionsDisabled}
        onclick={() => uninstallTarget && void executeUninstall(uninstallTarget)}>
        {m.workers_comp_uninstall_action()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<!-- Shared ResourceConflictDialog on 409 resource_in_use (with Force Drain & Uninstall option) -->
<ResourceConflictDialog
  bind:open={() => conflictOpen, setConflictOpen}
  title={m.workers_comp_uninstall_conflict_title({
    name: conflictTarget ? resolveWorkerComponentPresentation(conflictTarget, locale).title : '',
  })}
  description={m.workers_comp_uninstall_conflict_desc()}
  blockers={conflictBlockers}
  retrying={conflictRetrying}
  onRetry={conflictTarget ? () => executeUninstall(conflictTarget!, { fromConflict: true }) : undefined}
  forcing={conflictForcing}
  forceLabel={m.workers_comp_uninstall_force_action()}
  onForce={conflictTarget ? () => executeUninstall(conflictTarget!, { force: true, fromConflict: true }) : undefined} />
