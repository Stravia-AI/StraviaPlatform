<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowDownIcon from '@lucide/svelte/icons/arrow-down'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import FolderOpenIcon from '@lucide/svelte/icons/folder-open'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'

import {
  DESKTOP_WORKER_STATE_QUERY_KEY,
  desktopWorkerProgressPercent,
  desktopWorkerStateQueryOptions,
  isDesktopSidecarOperationActive,
  isDesktopWorkerReferenceConflict,
  isDesktopWorkerStoppedForPurge,
  migrateDesktopWorkerRuntimeRoot,
  pickDesktopWorkerPath,
  purgeDesktopWorkerStorage,
  shouldShowIrisStorageTier,
  subscribeDesktopWorkerState,
  totalDiskUsageBytes,
  type DesktopWorkerState,
  type WorkerStoragePurgeScope,
} from '#lib/desktop-worker.js'
import {
  desktopOperationStageLabel,
  formatDesktopWorkerError,
  localizeDesktopWorkerError,
  type DesktopWorkerErrorPresentation,
} from '#lib/desktop-worker-presentation.js'
import { formatBytes } from '#lib/format.js'
import type { ResourceBlocker } from '#lib/types/worker.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Item from '#lib/components/ui/item/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  /** True only when EE / browser capability signals exist (strictly false in CE). */
  hasBrowserCapability?: boolean
  /**
   * Controls presentation by placement:
   * - `'global-settings'`: compact summary card when a local Sidecar worker exists, or full inline fallback when none exists yet.
   * - `'worker-detail'`: full storage management embedded directly in `/admin/workers/[id]?view=settings`.
   */
  context?: 'global-settings' | 'worker-detail'
}

interface StorageTierItem {
  scope: WorkerStoragePurgeScope
  label: string
  description: string
  bytes: number
}

let { hasBrowserCapability = false, context = 'global-settings' }: Props = $props()

const queryClient = useQueryClient()
const workerStateQuery = createQuery(() => desktopWorkerStateQueryOptions())
const workerState = $derived<DesktopWorkerState | null>(workerStateQuery.data ?? null)

function publishWorkerState(next: DesktopWorkerState): void {
  // 主动获取的快照比推送或本机操作结果旧，不能随后覆盖进度。
  void queryClient.cancelQueries({ queryKey: DESKTOP_WORKER_STATE_QUERY_KEY, exact: true })
  queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, next)
}

$effect(() => subscribeDesktopWorkerState(publishWorkerState))

const isWorkerDetail = $derived(context === 'worker-detail')
const workerDetailId = $derived(workerState?.worker_id?.trim() || null)
const workerDetailPath = $derived(
  workerDetailId
    ? `/admin/workers/${encodeURIComponent(workerDetailId)}?view=settings#worker-runtime`
    : '/admin/workers',
)
const showCompactSummary = $derived(!isWorkerDetail && workerDetailId !== null)

const activeOperation = $derived(
  workerState && isDesktopSidecarOperationActive(workerState.operation_progress)
    ? workerState.operation_progress
    : null,
)
const activeMigrationProgress = $derived(activeOperation?.kind === 'migration' ? activeOperation : null)
const otherOperationActive = $derived(Boolean(activeOperation && activeOperation.kind !== 'migration'))

const isStoppedForPurge = $derived(isDesktopWorkerStoppedForPurge(workerState))
const isSidecarActiveBeforeMigration = $derived(
  Boolean(workerState && (workerState.enabled || workerState.process_state !== 'stopped')),
)

const breakdown = $derived(workerState?.disk_usage_breakdown ?? null)
const showIrisTier = $derived(shouldShowIrisStorageTier({ hasBrowserCapability, breakdown }))
const totalBytes = $derived(totalDiskUsageBytes(breakdown))

const visibleStorageTiers = $derived.by((): StorageTierItem[] => {
  const usage = breakdown
  const items: StorageTierItem[] = [
    {
      scope: 'worker_core',
      label: m.settings_worker_runtime_tier_worker_core_label(),
      description: m.settings_worker_runtime_tier_worker_core_desc(),
      bytes: Math.max(0, usage?.worker_core ?? 0),
    },
    {
      scope: 'engine_audio',
      label: m.settings_worker_runtime_tier_engine_audio_label(),
      description: m.settings_worker_runtime_tier_engine_audio_desc(),
      bytes: Math.max(0, usage?.engine_audio ?? 0),
    },
  ]
  if (usage?.engine_llama != null) {
    items.push({
      scope: 'engine_llama',
      label: m.settings_worker_runtime_tier_engine_llama_label(),
      description: m.settings_worker_runtime_tier_engine_llama_desc(),
      bytes: Math.max(0, usage.engine_llama),
    })
  }
  if (showIrisTier) {
    items.push({
      scope: 'iris_bundle',
      label: m.settings_worker_runtime_tier_iris_bundle_label(),
      description: m.settings_worker_runtime_tier_iris_bundle_desc(),
      bytes: Math.max(0, usage?.iris_bundle ?? 0),
    })
  }
  items.push(
    {
      scope: 'models',
      label: m.settings_worker_runtime_tier_models_label(),
      description: m.settings_worker_runtime_tier_models_desc(),
      bytes: Math.max(0, usage?.models ?? 0),
    },
    {
      scope: 'worker_state',
      label: m.settings_worker_runtime_tier_worker_state_label(),
      description: m.settings_worker_runtime_tier_worker_state_desc(),
      bytes: Math.max(0, usage?.worker_state ?? 0),
    },
  )
  return items
})

// ── Runtime Root Migration ──

let pickingTarget = $state(false)
let pendingMigrationTarget = $state<string | null>(null)
let migrationConfirmOpen = $state(false)
let migrating = $state(false)
let migrationError = $state<DesktopWorkerErrorPresentation | null>(null)

const showMigrationProgress = $derived(Boolean(activeMigrationProgress) || migrating)
const migrationPercent = $derived(desktopWorkerProgressPercent(activeMigrationProgress))
const migrationStageText = $derived(
  activeMigrationProgress
    ? desktopOperationStageLabel(activeMigrationProgress.stage, undefined, activeMigrationProgress.kind)
    : desktopOperationStageLabel('preparing', undefined, 'migration'),
)
const storageActionsBusy = $derived(pickingTarget || migrating || Boolean(activeOperation))

function syncDesktopWorkerCache(next: DesktopWorkerState): void {
  publishWorkerState(next)
  void queryClient.invalidateQueries({ queryKey: ['workers'] })
  if (next.worker_id) {
    void queryClient.invalidateQueries({ queryKey: ['worker', next.worker_id] })
    void queryClient.invalidateQueries({ queryKey: ['worker-components', next.worker_id] })
    void queryClient.invalidateQueries({ queryKey: ['worker-models', next.worker_id] })
  }
}

async function handlePickMigrationTarget(): Promise<void> {
  if (!workerState || storageActionsBusy) return
  pickingTarget = true
  migrationError = null
  try {
    const picked = await pickDesktopWorkerPath({
      mode: 'directory',
      title: m.settings_worker_runtime_pick_target_title(),
      default_path: workerState.runtime_root || undefined,
    })
    const trimmed = picked?.trim()
    if (!trimmed) return
    pendingMigrationTarget = trimmed
    migrationConfirmOpen = true
  } catch (err) {
    migrationError = formatDesktopWorkerError(err)
  } finally {
    pickingTarget = false
  }
}

function handleMigrationDialogOpenChange(nextOpen: boolean): void {
  migrationConfirmOpen = nextOpen
  if (!nextOpen) {
    pendingMigrationTarget = null
  }
}

async function confirmMigration(): Promise<void> {
  const targetPath = pendingMigrationTarget
  if (!targetPath || storageActionsBusy) return
  migrating = true
  migrationError = null
  try {
    const next = await migrateDesktopWorkerRuntimeRoot(targetPath)
    syncDesktopWorkerCache(next)
    handleMigrationDialogOpenChange(false)
    toast.success(m.settings_worker_runtime_migration_success())
  } catch (err) {
    migrationError = formatDesktopWorkerError(err)
    void workerStateQuery.refetch()
  } finally {
    migrating = false
  }
}

// ── Tiered Storage Purge & Reference Conflict Override ──

let purgeDialogOpen = $state(false)
let selectedScopes = $state<WorkerStoragePurgeScope[]>([])
let purging = $state(false)
let purgeError = $state<DesktopWorkerErrorPresentation | null>(null)

let conflictDialogOpen = $state(false)
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictScopes = $state<WorkerStoragePurgeScope[]>([])
let conflictRetrying = $state(false)
let conflictForcing = $state(false)
const canResolveConflict = $derived(conflictScopes.length > 0 && isStoppedForPurge && !storageActionsBusy)

const effectiveSelectedScopes = $derived(
  visibleStorageTiers.filter((tier) => selectedScopes.includes(tier.scope)).map((tier) => tier.scope),
)
const selectedReclaimableBytes = $derived(
  visibleStorageTiers.filter((tier) => selectedScopes.includes(tier.scope)).reduce((sum, tier) => sum + tier.bytes, 0),
)
const purgeSubmitDisabled = $derived(
  purging || !isStoppedForPurge || effectiveSelectedScopes.length === 0 || migrating || Boolean(activeOperation),
)

function openPurgeDialog(): void {
  if (storageActionsBusy) return
  selectedScopes = []
  purgeError = null
  purgeDialogOpen = true
}

function handlePurgeDialogOpenChange(nextOpen: boolean): void {
  purgeDialogOpen = nextOpen
  if (!nextOpen) {
    purgeError = null
  }
}

function togglePurgeScope(scope: WorkerStoragePurgeScope, checked: boolean): void {
  purgeError = null
  if (checked) {
    if (!selectedScopes.includes(scope)) {
      selectedScopes = [...selectedScopes, scope]
    }
  } else {
    selectedScopes = selectedScopes.filter((item) => item !== scope)
  }
}

async function executePurge(
  scopes: readonly WorkerStoragePurgeScope[],
  options: { force?: boolean; fromConflict?: boolean } = {},
): Promise<void> {
  if (scopes.length === 0 || purging || conflictRetrying || conflictForcing || storageActionsBusy || !isStoppedForPurge)
    return
  if (options.force) conflictForcing = true
  else if (options.fromConflict) conflictRetrying = true
  else purging = true
  purgeError = null

  try {
    const next = await purgeDesktopWorkerStorage(scopes, Boolean(options.force))
    syncDesktopWorkerCache(next)
    toast.success(m.settings_worker_runtime_purge_success())
    purgeDialogOpen = false
    conflictDialogOpen = false
    selectedScopes = []
    conflictScopes = []
    conflictBlockers = []
  } catch (err) {
    const conflict = isDesktopWorkerReferenceConflict(err)
    if (conflict) {
      purgeDialogOpen = false
      conflictScopes = [...scopes]
      conflictBlockers = conflict.blockers ?? []
      conflictDialogOpen = true
    } else if (options.fromConflict) {
      toast.error(localizeDesktopWorkerError(err))
      void workerStateQuery.refetch()
    } else {
      purgeError = formatDesktopWorkerError(err)
      void workerStateQuery.refetch()
    }
  } finally {
    purging = false
    conflictRetrying = false
    conflictForcing = false
  }
}
</script>

{#snippet headerAction()}
  <Button variant="outline" size="sm" href={resolve(workerDetailPath)} data-slot="worker-runtime-manage-link">
    {workerDetailId ? m.settings_worker_runtime_manage_storage() : m.settings_worker_runtime_open_workers()}
    <ArrowUpRightIcon data-icon="inline-end" />
  </Button>
{/snippet}

{#snippet migrationProgressBlock()}
  <div
    data-slot="runtime-root-migration-progress"
    aria-live="polite"
    class="flex flex-col gap-2 rounded-b-lg border-t border-border/60 bg-muted/20 px-4 py-3">
    <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-1">
      <StatusIndicator compact tone="warning" label={migrationStageText} />
      {#if activeMigrationProgress && activeMigrationProgress.total_bytes != null && activeMigrationProgress.total_bytes > 0}
        <span class="font-technical shrink-0 text-xs text-muted-foreground tabular-nums">
          {formatBytes(activeMigrationProgress.completed_bytes)} / {formatBytes(activeMigrationProgress.total_bytes)}
          {#if migrationPercent != null}
            ({migrationPercent}%)
          {/if}
        </span>
      {:else if activeMigrationProgress && activeMigrationProgress.completed_bytes > 0}
        <span class="font-technical shrink-0 text-xs text-muted-foreground tabular-nums">
          {formatBytes(activeMigrationProgress.completed_bytes)}
        </span>
      {/if}
    </div>
    <Progress value={migrationPercent} max={100} aria-label={migrationStageText} />
  </div>
{/snippet}

{#snippet purgeStopLinkNote()}
  <a
    href={resolve(workerDetailPath)}
    data-slot="worker-runtime-purge-stop-link"
    class="mt-1 inline-flex w-fit items-center gap-1 text-xs font-medium text-primary underline-offset-4 hover:underline">
    <span>{m.settings_worker_runtime_purge_stop_link()}</span>
    <ArrowUpRightIcon class="size-3.5 shrink-0" aria-hidden="true" />
  </a>
{/snippet}

<SettingsSection
  id="worker-runtime"
  data-slot="desktop-worker-runtime-settings"
  title={m.settings_worker_runtime_title()}
  action={isWorkerDetail ? undefined : headerAction}>
  {#if workerStateQuery.isPending && !workerState}
    <div class="flex flex-col gap-2.5 p-4" aria-busy="true">
      <Skeleton class="h-10 w-full" />
      {#if isWorkerDetail}
        <Skeleton class="h-24 w-full" />
        <Skeleton class="h-9 w-full" />
      {/if}
    </div>
  {:else if workerStateQuery.isError && !workerState}
    <div class="p-4">
      <RequestFailure
        title={m.settings_worker_runtime_load_failed()}
        message={localizeDesktopWorkerError(workerStateQuery.error)}
        retry={() => void workerStateQuery.refetch()}
        retrying={workerStateQuery.isFetching} />
    </div>
  {:else if workerState}
    {#if showCompactSummary}
      <!-- Compact Summary Card (Global Settings when a local Sidecar worker exists) -->
      <div data-slot="worker-runtime-summary">
        <Item.Root class="@container/setting-row px-(--settings-row-inset,1rem)">
          <Item.Content class="basis-64">
            <Item.Title>{m.settings_worker_runtime_root_label()}</Item.Title>
            <TechnicalValue
              value={workerState.runtime_root || '—'}
              copyable={Boolean(workerState.runtime_root)}
              class="max-w-full whitespace-normal break-all text-muted-foreground" />
          </Item.Content>
          <Item.Actions
            class="flex w-full items-baseline justify-between gap-2 border-t border-border/40 pt-2 @min-[32rem]/setting-row:w-auto @min-[32rem]/setting-row:shrink-0 @min-[32rem]/setting-row:flex-col @min-[32rem]/setting-row:items-end @min-[32rem]/setting-row:gap-0.5 @min-[32rem]/setting-row:border-t-0 @min-[32rem]/setting-row:pt-0">
            <span class="text-xs leading-snug text-muted-foreground">
              {m.settings_worker_runtime_disk_usage_title()}
            </span>
            <span data-slot="disk-usage-total" class="font-technical text-sm font-medium text-foreground tabular-nums">
              {formatBytes(totalBytes)}
            </span>
          </Item.Actions>
        </Item.Root>

        {#if showMigrationProgress}
          {@render migrationProgressBlock()}
        {/if}
      </div>
    {:else}
      <!-- Runtime Root Path Row -->
      <SettingRow title={m.settings_worker_runtime_root_label()} layout="auto">
        {#snippet note()}
          <div class="mt-0.5 min-w-0">
            <TechnicalValue
              value={workerState.runtime_root || '—'}
              copyable={Boolean(workerState.runtime_root)}
              class="max-w-full whitespace-normal break-all text-muted-foreground" />
          </div>
        {/snippet}
        <Button
          type="button"
          variant="outline"
          size="sm"
          data-slot="migrate-runtime-root-btn"
          disabled={storageActionsBusy}
          aria-busy={pickingTarget || migrating}
          onclick={() => void handlePickMigrationTarget()}>
          {#if pickingTarget || migrating}
            <Spinner data-icon="inline-start" />
          {:else}
            <FolderOpenIcon data-icon="inline-start" />
          {/if}
          {m.settings_worker_runtime_migrate_action()}
        </Button>
      </SettingRow>

      <!-- Live Migration Progress Block -->
      {#if showMigrationProgress && !migrationConfirmOpen}
        {@render migrationProgressBlock()}
      {:else if otherOperationActive}
        <div
          data-slot="worker-runtime-operation-notice"
          role="status"
          class="flex flex-wrap items-center gap-2 rounded-b-lg border-t border-border/60 bg-muted/20 px-4 py-2.5 text-xs text-muted-foreground">
          <StatusIndicator
            compact
            tone="warning"
            label={desktopOperationStageLabel(activeOperation?.stage, undefined, activeOperation?.kind)} />
          <span class="min-w-0 flex-1 text-pretty">{m.settings_worker_runtime_other_op_active()}</span>
        </div>
      {/if}

      <!-- Inline Migration Error Alert -->
      {#if migrationError && !migrationConfirmOpen}
        <div class="border-t border-border/60 px-4 py-3" data-slot="runtime-root-migration-error">
          <Alert.Root variant="destructive">
            <TriangleAlertIcon />
            <Alert.Title class="flex flex-wrap items-center gap-2">
              <span>{m.settings_worker_runtime_migration_error_title()}</span>
              {#if migrationError.code}
                <Badge variant="outline" size="compact" class="font-technical">{migrationError.code}</Badge>
              {/if}
            </Alert.Title>
            <Alert.Description class="flex flex-col items-start gap-1.5">
              <span>{migrationError.message}</span>
              {#if migrationError.code !== 'MIGRATION_FAILED'}
                <span class="text-xs text-muted-foreground">
                  {m.settings_worker_runtime_migration_intact_note()}
                </span>
              {/if}
              {#if migrationError.rawDetail}
                <span class="font-technical text-xs text-muted-foreground [overflow-wrap:anywhere]">
                  {migrationError.rawDetail}
                </span>
              {/if}
              <Button
                type="button"
                variant="ghost"
                size="xs"
                class="-ms-2 mt-0.5"
                onclick={() => (migrationError = null)}>
                {m.common_close()}
              </Button>
            </Alert.Description>
          </Alert.Root>
        </div>
      {/if}

      <!-- Tiered Disk Usage Breakdown -->
      <div data-slot="disk-usage-breakdown" class="border-t border-border/60 px-4 py-3.5">
        <div class="mb-2 flex items-center justify-between gap-2">
          <span class="text-sm leading-snug font-medium text-foreground">
            {m.settings_worker_runtime_disk_usage_title()}
          </span>
        </div>
        <div class="overflow-hidden rounded-lg border border-border/70 bg-background/50">
          <dl class="divide-y divide-border/60">
            {#each visibleStorageTiers as tier (tier.scope)}
              <div data-tier={tier.scope} class="flex items-baseline justify-between gap-4 px-3 py-2">
                <dt class="min-w-0 flex-1">
                  <span class="block text-xs font-medium text-foreground">{tier.label}</span>
                  <span class="block text-xs text-muted-foreground text-pretty">{tier.description}</span>
                </dt>
                <dd
                  class={[
                    'font-technical shrink-0 text-right text-xs tabular-nums',
                    tier.bytes > 0 ? 'text-foreground' : 'text-muted-foreground',
                  ]}>
                  {formatBytes(tier.bytes)}
                </dd>
              </div>
            {/each}
            <div data-slot="disk-usage-total" class="flex items-center justify-between gap-4 bg-muted/30 px-3 py-2">
              <dt class="text-xs font-medium text-foreground">{m.settings_worker_runtime_disk_total()}</dt>
              <dd class="font-technical shrink-0 text-right text-xs font-medium text-foreground tabular-nums">
                {formatBytes(totalBytes)}
              </dd>
            </div>
          </dl>
        </div>
      </div>

      <!-- Tiered Disk Cleanup Row -->
      <SettingRow
        class="border-t border-border/60"
        title={m.settings_worker_runtime_purge_row_title()}
        description={!isStoppedForPurge
          ? isWorkerDetail
            ? m.settings_worker_runtime_purge_stop_header_hint()
            : m.settings_worker_runtime_purge_stop_required()
          : m.settings_worker_runtime_purge_row_desc()}
        note={!isStoppedForPurge && !isWorkerDetail ? purgeStopLinkNote : undefined}
        layout="auto">
        <Button
          type="button"
          variant="outline"
          size="sm"
          data-slot="open-purge-dialog-btn"
          disabled={storageActionsBusy}
          onclick={openPurgeDialog}>
          <Trash2Icon data-icon="inline-start" />
          {m.settings_worker_runtime_purge_open_action()}
        </Button>
      </SettingRow>
    {/if}
  {/if}
</SettingsSection>

{#if !showCompactSummary}
  <!-- Migration Confirmation AlertDialog -->
  <AlertDialog.Root bind:open={() => migrationConfirmOpen, handleMigrationDialogOpenChange} pending={migrating}>
    <AlertDialog.Content
      data-slot="runtime-root-migration-dialog"
      class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg">
      <AlertDialog.Header class="place-items-start! text-left!">
        <AlertDialog.Title>{m.settings_worker_runtime_migration_confirm_title()}</AlertDialog.Title>
        <AlertDialog.Description class="text-pretty">
          {isSidecarActiveBeforeMigration
            ? m.settings_worker_runtime_migration_confirm_desc_running()
            : m.settings_worker_runtime_migration_confirm_desc_stopped()}
        </AlertDialog.Description>
      </AlertDialog.Header>

      {#if workerState && pendingMigrationTarget}
        <div class="flex flex-col gap-2 rounded-lg border border-border/80 bg-muted/25 p-3">
          <div class="min-w-0 space-y-0.5">
            <span class="block text-xs font-medium text-muted-foreground">
              {m.settings_worker_runtime_migration_source_label()}
            </span>
            <p class="font-technical text-xs text-muted-foreground break-all">
              {workerState.runtime_root || '—'}
            </p>
          </div>
          <div class="flex items-center gap-2 text-muted-foreground" aria-hidden="true">
            <ArrowDownIcon class="size-3.5 shrink-0" />
            <span class="h-px flex-1 bg-border/80"></span>
          </div>
          <div class="min-w-0 space-y-0.5">
            <span class="block text-xs font-medium text-muted-foreground">
              {m.settings_worker_runtime_migration_target_label()}
            </span>
            <p class="font-technical text-xs font-medium text-foreground break-all">
              {pendingMigrationTarget}
            </p>
          </div>
        </div>
      {/if}

      {#if showMigrationProgress}
        {@render migrationProgressBlock()}
      {:else if migrationError}
        <Alert.Root variant="destructive">
          <Alert.Title>{m.settings_worker_runtime_migration_error_title()}</Alert.Title>
          <Alert.Description>{migrationError.message}</Alert.Description>
        </Alert.Root>
      {/if}
      <AlertDialog.Footer class="flex-row! flex-wrap justify-end gap-2">
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action
          data-slot="confirm-runtime-root-migration-btn"
          disabled={storageActionsBusy}
          onclick={() => void confirmMigration()}>
          {m.settings_worker_runtime_migration_confirm_action()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>

  <!-- Tiered Storage Purge AlertDialog -->
  <AlertDialog.Root bind:open={() => purgeDialogOpen, handlePurgeDialogOpenChange} pending={purging}>
    <AlertDialog.Content
      data-slot="worker-storage-purge-dialog"
      class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg">
      <AlertDialog.Header class="place-items-start! text-left!">
        <AlertDialog.Title>{m.settings_worker_runtime_purge_dialog_title()}</AlertDialog.Title>
        <AlertDialog.Description class="text-pretty">
          {m.settings_worker_runtime_purge_dialog_desc()}
        </AlertDialog.Description>
      </AlertDialog.Header>

      <div class="flex min-w-0 flex-col gap-3">
        {#if !isStoppedForPurge}
          <Alert.Root variant="warning" data-slot="worker-storage-purge-stop-warning">
            <TriangleAlertIcon />
            <Alert.Description class="flex flex-col items-start gap-1.5">
              <span>
                {isWorkerDetail
                  ? m.settings_worker_runtime_purge_stop_header_hint()
                  : m.settings_worker_runtime_purge_stop_required()}
              </span>
              {#if !isWorkerDetail}
                <a
                  href={resolve(workerDetailPath)}
                  class="inline-flex w-fit items-center gap-1 text-xs font-medium text-primary underline-offset-4 hover:underline"
                  onclick={() => (purgeDialogOpen = false)}>
                  <span>{m.settings_worker_runtime_purge_stop_link()}</span>
                  <ArrowUpRightIcon class="size-3.5 shrink-0" aria-hidden="true" />
                </a>
              {/if}
            </Alert.Description>
          </Alert.Root>
        {/if}

        <div class="max-h-[45svh] divide-y divide-border/70 overflow-y-auto rounded-lg border border-border">
          {#each visibleStorageTiers as tier (tier.scope)}
            {@const checked = selectedScopes.includes(tier.scope)}
            <label
              for={`purge-scope-${tier.scope}`}
              data-purge-scope={tier.scope}
              class={[
                'flex cursor-pointer items-start gap-3 px-3 py-2.5 transition-colors duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
                checked ? 'bg-muted/35' : 'hover:bg-muted/20',
                purging && 'pointer-events-none opacity-60',
              ]}>
              <Checkbox
                id={`purge-scope-${tier.scope}`}
                {checked}
                disabled={purging}
                class="mt-0.5"
                onCheckedChange={(nextChecked) => togglePurgeScope(tier.scope, nextChecked === true)} />
              <div class="min-w-0 flex-1 space-y-0.5">
                <div class="flex items-baseline justify-between gap-3">
                  <span class="text-sm leading-snug font-medium text-foreground">{tier.label}</span>
                  <span
                    class={[
                      'font-technical shrink-0 text-right text-xs tabular-nums',
                      tier.bytes > 0 ? 'text-foreground' : 'text-muted-foreground',
                    ]}>
                    {formatBytes(tier.bytes)}
                  </span>
                </div>
                <p class="text-xs leading-normal text-pretty text-muted-foreground">{tier.description}</p>
              </div>
            </label>
          {/each}
        </div>

        <div
          data-slot="worker-storage-purge-summary"
          class="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/80 bg-muted/30 px-3 py-2 text-xs">
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-medium text-foreground">{m.settings_worker_runtime_purge_reclaimable_label()}</span>
            <span class="text-muted-foreground">
              {effectiveSelectedScopes.length > 0
                ? m.settings_worker_runtime_purge_selected_count({ count: effectiveSelectedScopes.length })
                : m.settings_worker_runtime_purge_select_hint()}
            </span>
          </div>
          <span class="font-technical font-medium text-foreground tabular-nums">
            {formatBytes(selectedReclaimableBytes)}
          </span>
        </div>

        {#if purgeError}
          <Alert.Root variant="destructive" data-slot="worker-storage-purge-error">
            <TriangleAlertIcon />
            <Alert.Description class="flex flex-col gap-1">
              <div class="flex flex-wrap items-center gap-2">
                <span>{purgeError.message}</span>
                {#if purgeError.code}
                  <Badge variant="outline" size="compact" class="font-technical">{purgeError.code}</Badge>
                {/if}
              </div>
              {#if purgeError.rawDetail}
                <span class="font-technical text-xs text-muted-foreground [overflow-wrap:anywhere]">
                  {purgeError.rawDetail}
                </span>
              {/if}
            </Alert.Description>
          </Alert.Root>
        {/if}
      </div>

      <AlertDialog.Footer class="flex-row! flex-wrap justify-end gap-2">
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action
          variant="destructive"
          data-slot="confirm-worker-storage-purge-btn"
          disabled={purgeSubmitDisabled}
          onclick={() => void executePurge(effectiveSelectedScopes)}>
          {#if !purging}<Trash2Icon data-icon="inline-start" />{/if}
          {m.settings_worker_runtime_purge_submit()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>

  <!-- Shared ResourceConflictDialog on RESOURCE_IN_USE with Force Purge override -->
  <ResourceConflictDialog
    bind:open={conflictDialogOpen}
    title={m.settings_worker_runtime_purge_conflict_title()}
    description={m.settings_worker_runtime_purge_conflict_desc()}
    blockers={conflictBlockers}
    retrying={conflictRetrying}
    onRetry={canResolveConflict ? () => executePurge(conflictScopes, { fromConflict: true }) : undefined}
    forcing={conflictForcing}
    forceLabel={m.settings_worker_runtime_purge_force_action()}
    onForce={canResolveConflict
      ? () => executePurge(conflictScopes, { force: true, fromConflict: true })
      : undefined} />
{/if}
