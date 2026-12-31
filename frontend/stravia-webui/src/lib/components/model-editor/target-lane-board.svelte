<script lang="ts">
import { createRpmQuery, indexRpmLimits } from '#lib/rpm.js'
import * as m from '#lib/paraglide/messages.js'
import ArrowDownIcon from '@lucide/svelte/icons/arrow-down'
import ArrowUpIcon from '@lucide/svelte/icons/arrow-up'
import CirclePlusIcon from '@lucide/svelte/icons/circle-plus'
import CpuIcon from '@lucide/svelte/icons/cpu'
import EllipsisIcon from '@lucide/svelte/icons/ellipsis'
import GripVerticalIcon from '@lucide/svelte/icons/grip-vertical'
import MergeIcon from '@lucide/svelte/icons/merge'
import PlusIcon from '@lucide/svelte/icons/plus'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import UserRoundPlusIcon from '@lucide/svelte/icons/user-round-plus'
import type { ComponentProps } from 'svelte'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { Provider, RoutePurpose, WorkerSummaryView } from '#lib/types.js'
import ModelSpecification from '#lib/components/model-specification.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import {
  countDistinctTargetAccounts,
  hasOtherSameTypeProvidersForModel,
  type RouteTargetForm,
  type RouteTargetGroupScope,
  type RouteTargetInsertion,
  type RouteTargetModelGroup,
} from '../route-targets-form.js'
import type { createTargetLanes } from './target-lanes.svelte.js'
import type { createTargetRuntime } from './target-runtime.svelte.js'
import TargetDock from './target-dock.svelte'
import TargetStatusMark from './target-status-mark.svelte'
import {
  formatGroupConfigSummary,
  groupDisplayName,
  groupModelSummary,
  insertionLabel,
  layerStatsLabel,
  providerTypeLabel,
  routeProviderIdsForModel,
  selectedSummary,
  targetIssueLabels,
  targetModelIdentity,
  targetProviderLabel,
} from './target-display.js'

type TargetMark = ComponentProps<typeof TargetStatusMark>
type TargetLanesController = ReturnType<typeof createTargetLanes>
type TargetRuntimeController = ReturnType<typeof createTargetRuntime>

interface Props {
  targets: readonly RouteTargetForm[]
  lanes: TargetLanesController
  runtime: TargetRuntimeController
  purpose: RoutePurpose | null
  providers: readonly Provider[]
  availableProviders: readonly Provider[]
  providerById: ReadonlyMap<string, Provider>
  workers: readonly WorkerSummaryView[]
  providerDescriptorNames: ReadonlyMap<string, string>
  workersEnabled: boolean
  savedRouteId: string
  onAddTarget: () => void
  onEditTarget: (target: RouteTargetForm) => void
  onRemoveTarget: (target: RouteTargetForm) => void
  onOpenGroupConfig: (scope: RouteTargetGroupScope, modelId: string, providerType: string) => void
  onOpenBatchAdd: (scope: RouteTargetGroupScope, modelId: string, providerType: string) => void
  onOpenWorkerBatchAddForLane: (scope: RouteTargetGroupScope) => void
}

let {
  targets,
  lanes,
  runtime,
  purpose,
  providers,
  availableProviders,
  providerById,
  workers,
  providerDescriptorNames,
  workersEnabled,
  savedRouteId,
  onAddTarget,
  onEditTarget,
  onRemoveTarget,
  onOpenGroupConfig,
  onOpenBatchAdd,
  onOpenWorkerBatchAddForLane,
}: Props = $props()

const activeDrag = $derived(lanes.activeDrag)
const isDragging = $derived(activeDrag !== null)
const draggedKeys = $derived(lanes.draggedKeys)
const targetLanes = $derived(lanes.targetLanes)
const disabledTargets = $derived(lanes.disabledTargets)
const enabledTargetCount = $derived(targets.length - disabledTargets.length)

function targetIndex(target: RouteTargetForm): number {
  return targets.findIndex((candidate) => candidate.key === target.key)
}

// 路由页只观察已加载的设置，不为徽章单独请求全局配置。
const rpm = createRpmQuery({ enabled: false })
const limits = $derived.by(() => {
  const groups = Map.groupBy(rpm.data?.destinations ?? [], (item) => item.provider_id)
  return new Map(Array.from(groups, ([provider_id, items]) => [provider_id, indexRpmLimits(items, { provider_id })]))
})

function providerLabel(target: RouteTargetForm): string {
  return targetProviderLabel(target, providerById, workers)
}

function typeLabel(providerType: string): string {
  return providerTypeLabel(providerType, providerById, workers, providerDescriptorNames)
}
</script>

{#snippet priorityConnector(
  insertion: RouteTargetInsertion,
  position: string,
  upperLayer: number | null,
  lowerLayer: number | null,
)}
  {@const isBetween = insertion.position === 'between'}
  {@const label = insertionLabel(insertion, upperLayer, lowerLayer)}
  <div
    data-slot="target-priority-connector"
    data-position={position}
    data-upper-priority={insertion.position === 'between' ? insertion.upperPriority : undefined}
    data-lower-priority={insertion.position === 'between' ? insertion.lowerPriority : undefined}
    class={[
      'relative mx-auto flex w-full items-center justify-center rounded-lg border transition-[border-color,background-color,color] duration-150 motion-reduce:transition-none',
      isBetween ? 'min-h-6 text-center' : 'h-6',
      isDragging
        ? 'border-dashed border-brand/60 bg-brand/5 text-brand data-[drag-over=true]:border-brand data-[drag-over=true]:bg-brand/20'
        : 'border-transparent text-muted-foreground',
    ]}
    role="group"
    aria-label={label}>
    {#if isDragging}
      <span class="inline-flex items-center gap-1.5 rounded-md bg-background/90 px-2.5 py-0.5 text-xs font-medium">
        <PlusIcon class="size-3.5" aria-hidden="true" />
        {label}
      </span>
    {:else if isBetween}
      <span class="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
        <ArrowDownIcon class="size-3.5 shrink-0" aria-hidden="true" />
        {m.model_editor_layer_fallback_connector()}
      </span>
    {/if}
  </div>
{/snippet}

{#snippet targetLimits(target: RouteTargetForm)}
  {#if target.backendKind === 'provider'}
    {@const total = providerById.get(target.providerId)?.rpm_limit}
    {@const limit = limits.get(target.providerId)?.get(target.model)}
    {#if limit != null}<Badge size="compact" variant="secondary">{m.rpm_value({ limit })}</Badge>{/if}
    {#if total != null}<Badge size="compact" variant="outline">{m.rpm_provider_limit({ limit: total })}</Badge>{/if}
  {/if}
{/snippet}

{#snippet targetControls(target: RouteTargetForm, mark: TargetMark | undefined)}
  <div class="flex shrink-0 items-center">
    <span
      data-slot="target-drag-handle"
      role="presentation"
      class="flex h-8 w-6 shrink-0 cursor-grab touch-none items-center justify-center rounded text-muted-foreground transition-colors select-none group-hover:text-foreground active:cursor-grabbing pointer-coarse:size-9 @2xl/targets:h-6"
      onpointerdown={(event) => lanes.startTargetPointerDrag(event, target, true)}
      onclick={() => onEditTarget(target)}>
      <GripVerticalIcon class="size-4" aria-hidden="true" />
    </span>
    {#if mark}<TargetStatusMark {...mark} />{/if}
  </div>
{/snippet}

{#snippet groupGrip(group: RouteTargetModelGroup)}
  <span
    data-slot="target-group-drag-handle"
    role="presentation"
    title={m.model_editor_group_drag_hint()}
    class="-my-1 -ml-1.5 flex size-9 shrink-0 cursor-grab touch-none items-center justify-center rounded text-muted-foreground hover:bg-muted hover:text-foreground active:cursor-grabbing @2xl/targets:size-7"
    onpointerdown={(event) => lanes.startGroupPointerDrag(event, group)}>
    <GripVerticalIcon class="size-4" aria-hidden="true" />
  </span>
{/snippet}

{#snippet groupConfigAction(group: RouteTargetModelGroup)}
  <Button
    type="button"
    variant="ghost"
    size="icon"
    class="size-9 @2xl/targets:size-7"
    aria-label={m.model_editor_group_config()}
    title={m.model_editor_group_config()}
    onclick={() => onOpenGroupConfig(group.scope, group.model, group.providerType)}>
    <SlidersHorizontalIcon />
  </Button>
{/snippet}

{#snippet targetIssues(labels: string[])}
  {#each labels as label (label)}
    <Badge variant="destructive" class="h-auto max-w-full whitespace-normal">{label}</Badge>
  {/each}
{/snippet}

<div class={['route-section-header items-center', targetLanes.length > 0 && 'mb-1']}>
  <div class="flex min-w-0 items-center gap-2">
    <h2 id="route-targets-title" class="route-section-title">{m.model_editor_request_destinations()}</h2>
    {#if savedRouteId}<Field.Help hint={m.model_editor_target_status_refresh_note()} />{/if}
  </div>
  <div class="flex flex-wrap items-center gap-2">
    {#if workersEnabled && workers.length > 0}
      <Button
        type="button"
        variant="outline"
        onclick={() =>
          onOpenWorkerBatchAddForLane(
            targetLanes[0] ? { enabled: true, priority: targetLanes[0].priority } : { enabled: true, priority: 0 },
          )}>
        <CpuIcon data-icon="inline-start" />{m.model_editor_batch_add_lane_action()}
      </Button>
    {/if}
    <Button type="button" variant="outline" onclick={onAddTarget}>
      <CirclePlusIcon data-icon="inline-start" />{m.model_editor_add_destination()}
    </Button>
  </div>
</div>

{#if savedRouteId && runtime.failed}
  <div class="mb-3 flex items-center gap-3">
    <StatusIndicator
      class="min-w-0 flex-1"
      tone="error"
      label={m.model_editor_target_status_unavailable({
        error: localizeBackendErrorMessage(runtime.targetStatusesQuery.error),
      })} />
    <Button
      type="button"
      variant="outline"
      size="sm"
      disabled={runtime.targetStatusesQuery.isFetching}
      onclick={() => void runtime.targetStatusesQuery.refetch()}>
      {#if runtime.targetStatusesQuery.isFetching}<Spinner data-icon="inline-start" />{/if}
      {m.common_retry()}
    </Button>
  </div>
{/if}

{#if targets.length > 0}
  <div class="flex flex-col gap-4">
    <div
      data-slot="target-lane-stack"
      class="relative min-w-0"
      role="group"
      aria-label={m.model_editor_enabled_targets()}>
      {#if targetLanes.length === 0}
        <div
          data-slot="target-priority-connector"
          data-position="empty"
          class={[
            'relative mx-auto flex min-h-16 w-full items-center justify-center rounded-lg border border-dashed transition-[border-color,background-color,color] duration-150 motion-reduce:transition-none',
            isDragging
              ? 'border-brand/60 bg-brand/5 text-brand data-[drag-over=true]:border-brand data-[drag-over=true]:bg-brand/20'
              : 'border-border/80 bg-muted/20 text-muted-foreground',
          ]}
          role="group"
          aria-label={m.model_editor_insert_higher_priority()}>
          <span class="inline-flex items-center gap-2 text-sm">
            <PlusIcon class="size-4" aria-hidden="true" />
            {m.model_editor_insert_higher_priority()}
          </span>
        </div>
      {:else}
        {@render priorityConnector({ position: 'top' }, 'top', null, null)}
        <div class="flex flex-col">
          {#each targetLanes as lane, laneIndex (lane.priority)}
            {@const laneScope = { enabled: true as const, priority: lane.priority }}
            {@const { groups, duplicatedModels: laneDuplicatedModels } = lanes.groupLane(lane.targets, laneScope)}
            <section
              data-slot="target-lane"
              data-priority={lane.priority}
              class={[
                'overflow-hidden rounded-lg border bg-card/40 transition-[border-color,background-color] duration-150 motion-reduce:transition-none',
                isDragging
                  ? 'border-dashed border-brand/60 bg-brand/[0.025] data-[drag-over=true]:border-brand data-[drag-over=true]:bg-brand/10'
                  : 'border-border',
              ]}
              aria-label={m.model_editor_layer_value({ index: laneIndex + 1 })}>
              <div class="flex items-center justify-between gap-1 border-b bg-muted/30 py-0.5 pr-1 pl-2.5">
                <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5">
                  <span
                    class={[
                      'inline-flex shrink-0 items-center rounded-md px-2 py-0.5 font-technical text-xs font-medium whitespace-nowrap tabular-nums',
                      laneIndex === 0
                        ? 'bg-brand text-brand-foreground'
                        : 'border border-border bg-background text-foreground',
                    ]}>
                    {m.model_editor_layer_value({ index: laneIndex + 1 })}
                  </span>
                  <span data-slot="target-lane-stats" class="text-xs text-muted-foreground tabular-nums">
                    {layerStatsLabel(groups.length, countDistinctTargetAccounts(lane.targets))}
                  </span>
                </div>
                <div class="flex shrink-0 items-center">
                  {#if workersEnabled && workers.length > 0}
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      class="h-9 @max-lg/targets:size-9 @2xl/targets:h-7"
                      title={m.model_editor_batch_add_lane_action()}
                      onclick={() => onOpenWorkerBatchAddForLane(laneScope)}>
                      <CpuIcon data-icon="inline-start" />
                      <span class="@max-lg/targets:sr-only">{m.model_editor_batch_add_lane_action()}</span>
                    </Button>
                  {/if}
                  {#if laneIndex > 0}
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      class="h-9 @max-xs/targets:size-9 @2xl/targets:h-7"
                      title={m.model_editor_layer_merge_upper()}
                      onclick={() =>
                        lanes.handleMergeLaneIntoUpper(lane.priority, targetLanes[laneIndex - 1].priority)}>
                      <MergeIcon data-icon="inline-start" />
                      <span class="@max-xs/targets:sr-only">{m.model_editor_layer_merge_upper()}</span>
                    </Button>
                  {/if}
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    class="size-9 @2xl/targets:size-7"
                    disabled={laneIndex === 0}
                    aria-label={m.model_editor_layer_move_up()}
                    title={m.model_editor_layer_move_up()}
                    onclick={() => lanes.handleSwapLanes(targetLanes[laneIndex - 1].priority, lane.priority)}>
                    <ArrowUpIcon />
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    class="size-9 @2xl/targets:size-7"
                    disabled={laneIndex === targetLanes.length - 1}
                    aria-label={m.model_editor_layer_move_down()}
                    title={m.model_editor_layer_move_down()}
                    onclick={() => lanes.handleSwapLanes(lane.priority, targetLanes[laneIndex + 1].priority)}>
                    <ArrowDownIcon />
                  </Button>
                </div>
              </div>

              <div class="divide-y divide-border">
                {#each groups as group (group.key)}
                  {@const first = group.targets[0]}
                  {@const isWorkerGroup = first.backendKind === 'worker'}
                  {@const groupSummary = groupModelSummary(group)}
                  {@const groupName = groupDisplayName(group, groupSummary)}
                  {@const showTechnicalId = Boolean(group.model.trim() && groupName !== group.model.trim())}
                  {@const groupTypeLabel = typeLabel(group.providerType)}
                  {@const showDisambiguatingType = Boolean(
                    !isWorkerGroup && groupTypeLabel && laneDuplicatedModels.has(group.model.trim()),
                  )}
                  {@const canBatchAdd =
                    !isWorkerGroup &&
                    Boolean(group.model.trim()) &&
                    hasOtherSameTypeProvidersForModel(
                      availableProviders,
                      group.providerType,
                      routeProviderIdsForModel(targets, group.model),
                    )}
                  {@const isPooled = !isWorkerGroup && group.targets.length >= 2}
                  {@const canStep = groups.length > 1}
                  {@const disableBlocked = enabledTargetCount <= group.targets.length}
                  {#snippet modelHeading(name: string, technical: boolean, muted = false)}
                    <div class="flex min-h-8 min-w-0 items-center gap-1 @2xl/targets:min-h-6">
                      {#if isPooled}{@render groupGrip(group)}{/if}
                      <span
                        title={name}
                        class={[
                          'truncate text-sm font-medium',
                          technical && 'font-technical',
                          muted && 'text-muted-foreground',
                        ]}>
                        {name}
                      </span>
                    </div>
                  {/snippet}
                  {#snippet modelLabels(providerDisabled = false)}
                    <div class="col-span-full flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5">
                      {#if showTechnicalId}
                        <span
                          class="max-w-full truncate font-technical text-xs text-muted-foreground"
                          title={group.model}>
                          {group.model}
                        </span>
                      {/if}
                      {#if isWorkerGroup}
                        <Badge size="compact" variant="outline" data-slot="target-worker-badge">
                          <CpuIcon class="size-3" aria-hidden="true" />
                          {m.model_editor_worker_badge()}
                        </Badge>
                      {/if}
                      {#if !isPooled}
                        <span
                          class={[
                            'max-w-full truncate rounded border px-1.5 py-0.5 text-xs font-medium leading-tight',
                            providerDisabled
                              ? 'border-dashed border-border/75 bg-muted/20 text-muted-foreground'
                              : 'border-border/75 bg-muted/35 text-foreground/90',
                          ]}>
                          {providerLabel(first)}
                        </span>
                        {@render targetLimits(first)}
                      {/if}
                      {#if (isPooled || showDisambiguatingType) && groupTypeLabel}
                        <Badge
                          size="compact"
                          variant="outline"
                          data-slot="target-provider-type"
                          class="max-w-full truncate">
                          {groupTypeLabel}
                        </Badge>
                      {/if}
                      {#if isPooled}
                        <Badge variant="secondary" class="tabular-nums">
                          {m.model_editor_group_accounts_count({ count: group.targets.length })}
                        </Badge>
                        {#if group.customTargets.length > 0}
                          <Badge variant="warning" class="tabular-nums">
                            {m.model_editor_group_custom_badge({ count: group.customTargets.length })}
                          </Badge>
                        {/if}
                      {:else}
                        {#if first.configMode === 'custom'}
                          <Badge size="compact" variant="warning">
                            {m.model_editor_custom_badge()}
                          </Badge>
                        {/if}
                      {/if}
                    </div>
                  {/snippet}
                  {#snippet modelDetails(issues?: string[])}
                    {@const config = formatGroupConfigSummary(group.sharedConfig, purpose, {
                      isWorker: isWorkerGroup,
                      maxQueueWaitMs: first.maxQueueWaitMs,
                    })}
                    <div
                      class={[
                        'col-span-full flex min-w-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-muted-foreground',
                        isPooled && '@lg/targets:pl-8 @2xl/targets:pl-6',
                      ]}>
                      {#if groupSummary}
                        <ModelSpecification specification={groupSummary.specification ?? {}} density="target" />
                      {/if}
                      {#if isPooled}
                        <button
                          type="button"
                          class="rounded text-left font-technical tabular-nums transition-colors hover:bg-muted hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-none"
                          onclick={() => onOpenGroupConfig(laneScope, group.model, group.providerType)}>
                          {config}
                        </button>
                      {:else}
                        <span class="font-technical tabular-nums">{config}</span>
                      {/if}
                      {#if issues}
                        {@render targetIssues(issues)}
                      {/if}
                    </div>
                  {/snippet}
                  <div
                    data-slot="target-model-group"
                    data-model={group.model}
                    data-provider-type={group.providerType}
                    data-backend-kind={isPooled ? undefined : first.backendKind}
                    data-pooled={isPooled ? 'true' : 'false'}
                    class={[
                      '@container/targets min-w-0 transition-opacity',
                      activeDrag?.kind === 'group' && activeDrag.key === group.key && 'opacity-50',
                    ]}>
                    <div
                      class={[
                        'grid min-w-0 items-start px-1.5 py-1',
                        isPooled ? 'grid-cols-[minmax(0,1fr)_auto]' : 'grid-cols-[auto_minmax(0,1fr)_auto]',
                        isPooled && 'border-b border-border/60 bg-muted/15',
                      ]}>
                      {#if !isPooled}
                        {@const { providerDisabled, mark } = runtime.targetPresentation(first)}
                        {@const issueLabels = targetIssueLabels(first, groupSummary, purpose, providers)}
                        {@const modelIdentity = targetModelIdentity(first, groupSummary)}
                        {@const isCustom = first.configMode === 'custom'}
                        {@const hasError = mark?.tone === 'error' || issueLabels.length > 0}
                        <div
                          data-slot="target-card"
                          data-enabled="true"
                          data-backend-kind={first.backendKind}
                          data-provider-disabled={providerDisabled ? 'true' : undefined}
                          data-key={first.key}
                          data-config-mode={first.configMode}
                          class={[
                            'group col-span-full row-start-1 grid min-w-0 grid-cols-subgrid items-start rounded-md border pt-0.5 transition-[border-color,background-color,opacity] data-[drag-over=true]:border-brand data-[drag-over=true]:bg-brand/10 motion-reduce:transition-none',
                            hasError
                              ? 'border-destructive/45 bg-destructive/[0.04]'
                              : providerDisabled
                                ? isCustom
                                  ? 'border-dashed border-warning/45 bg-muted/25 hover:bg-muted/40'
                                  : 'border-dashed border-border bg-muted/25 hover:bg-muted/40'
                                : isCustom
                                  ? 'border-warning/45 bg-warning/[0.04]'
                                  : 'border-transparent hover:bg-muted/50',
                            draggedKeys.has(first.key) && 'opacity-50',
                          ]}>
                          {@render targetControls(first, mark)}
                          <div
                            role="button"
                            tabindex="0"
                            aria-label={m.model_editor_edit_destination_value({ index: targetIndex(first) + 1 })}
                            class="col-span-2 grid min-w-0 cursor-grab grid-cols-subgrid gap-y-0.5 rounded-md pr-1.5 pb-1.5 pl-1 text-left select-none active:cursor-grabbing"
                            onpointerdown={(event) => lanes.startTargetPointerDrag(event, first, false)}
                            onclick={() => onEditTarget(first)}
                            onkeydown={(event) => lanes.handleTargetCardKeydown(event, first)}>
                            <div
                              class={[
                                'min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5',
                                showTechnicalId ? 'contents @lg/targets:flex' : 'flex',
                              ]}>
                              {@render modelHeading(modelIdentity.label, modelIdentity.technical, providerDisabled)}
                              {@render modelLabels(providerDisabled)}
                            </div>
                            {@render modelDetails(issueLabels)}
                          </div>
                        </div>
                      {:else}
                        <div
                          class="col-span-full row-start-1 grid min-w-0 grid-cols-subgrid gap-y-0.5 px-1.5 pt-0.5 pb-1.5">
                          <div class="contents min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 @lg/targets:flex">
                            {@render modelHeading(groupName, !showTechnicalId)}
                            {@render modelLabels()}
                          </div>
                          {@render modelDetails()}
                        </div>
                      {/if}

                      <div class="relative col-start-[-2] row-start-1 flex items-center text-muted-foreground">
                        {#if isPooled}
                          {@render groupConfigAction(group)}
                        {/if}
                        {#if canBatchAdd}
                          <Button
                            type="button"
                            variant="ghost"
                            size="icon"
                            class="size-9 @2xl/targets:size-7"
                            aria-label={m.model_editor_group_add_accounts()}
                            title={m.model_editor_group_add_accounts()}
                            onclick={() => onOpenBatchAdd(laneScope, group.model, group.providerType)}>
                            <UserRoundPlusIcon />
                          </Button>
                        {/if}
                        <DropdownMenu.Root>
                          <DropdownMenu.Trigger>
                            {#snippet child({ props })}
                              <Button
                                type="button"
                                variant="ghost"
                                size="icon"
                                class="size-9 @2xl/targets:size-7"
                                aria-label={isPooled
                                  ? m.model_editor_group_more_actions({ model: groupName })
                                  : m.model_editor_target_more_actions({ index: targetIndex(first) + 1 })}
                                {...props}>
                                <EllipsisIcon />
                              </Button>
                            {/snippet}
                          </DropdownMenu.Trigger>
                          <DropdownMenu.Content
                            align="end"
                            class="w-max max-w-[min(20rem,calc(100vw-1rem))] wrap-anywhere">
                            {#if targetLanes.length > 1 || canStep}
                              <DropdownMenu.Group>
                                {#if canStep}
                                  <DropdownMenu.Item
                                    onclick={() =>
                                      isPooled
                                        ? lanes.handleStepGroup(group, 'up')
                                        : lanes.handleStepSingleTarget(first, 'up')}>
                                    <ArrowUpIcon />
                                    {isPooled
                                      ? m.model_editor_group_move_up({ model: groupName })
                                      : m.model_editor_move_destination_value_up({ index: targetIndex(first) + 1 })}
                                  </DropdownMenu.Item>
                                  <DropdownMenu.Item
                                    onclick={() =>
                                      isPooled
                                        ? lanes.handleStepGroup(group, 'down')
                                        : lanes.handleStepSingleTarget(first, 'down')}>
                                    <ArrowDownIcon />
                                    {isPooled
                                      ? m.model_editor_group_move_down({ model: groupName })
                                      : m.model_editor_move_destination_value_down({ index: targetIndex(first) + 1 })}
                                  </DropdownMenu.Item>
                                {/if}
                                {#each targetLanes as destLane, destIdx (destLane.priority)}
                                  {#if destLane.priority !== lane.priority}
                                    <DropdownMenu.Item
                                      onclick={() => lanes.handleMoveGroupToExistingLayer(group, destLane.priority)}>
                                      {m.model_editor_group_move_to_layer({ index: destIdx + 1 })}
                                    </DropdownMenu.Item>
                                  {/if}
                                {/each}
                                {#if canStep}
                                  <DropdownMenu.Item onclick={() => lanes.handleSplitGroupToNewLayer(group, laneIndex)}>
                                    {m.model_editor_group_split_layer()}
                                  </DropdownMenu.Item>
                                {/if}
                              </DropdownMenu.Group>
                              <DropdownMenu.Separator />
                            {/if}
                            <DropdownMenu.Group>
                              <DropdownMenu.Item
                                variant={isPooled ? 'destructive' : 'default'}
                                disabled={disableBlocked}
                                onclick={() => lanes.handleDisableGroup(group)}>
                                {isPooled ? m.model_editor_group_disable() : m.model_editor_target_disable()}
                              </DropdownMenu.Item>
                              {#if !isPooled}
                                <DropdownMenu.Item
                                  variant="destructive"
                                  disabled={disableBlocked}
                                  onclick={() => onRemoveTarget(first)}>
                                  {m.model_editor_target_remove()}
                                </DropdownMenu.Item>
                              {/if}
                            </DropdownMenu.Group>
                          </DropdownMenu.Content>
                        </DropdownMenu.Root>
                      </div>
                    </div>

                    {#if isPooled}
                      <div class="flex flex-wrap gap-1 p-1.5">
                        {#each group.targets as target (target.key)}
                          {@const summary = selectedSummary(target)}
                          {@const { providerDisabled, mark } = runtime.targetPresentation(target)}
                          {@const issueLabels = targetIssueLabels(target, summary, purpose, providers)}
                          {@const modelIdentity = targetModelIdentity(target, summary)}
                          {@const isCustom = target.configMode === 'custom'}
                          {@const hasError = mark?.tone === 'error' || issueLabels.length > 0}
                          {@const timeoutDiffHint =
                            isCustom && target.firstTokenTimeoutSeconds !== group.sharedConfig.firstTokenTimeoutSeconds
                              ? `${target.firstTokenTimeoutSeconds}${m.model_editor_unit_seconds()}`
                              : ''}
                          <div
                            data-slot="target-card"
                            data-enabled="true"
                            data-provider-disabled={providerDisabled ? 'true' : undefined}
                            data-key={target.key}
                            data-config-mode={target.configMode}
                            class={[
                              'group flex min-h-9 max-w-full min-w-0 grow items-center rounded-md border text-sm transition-[border-color,background-color,opacity] hover:border-brand/50 data-[drag-over=true]:border-brand data-[drag-over=true]:bg-brand/10 motion-reduce:transition-none @lg/targets:grow-0 @2xl/targets:min-h-7',
                              hasError
                                ? 'border-destructive/50 bg-destructive/[0.04]'
                                : providerDisabled
                                  ? isCustom
                                    ? 'border-dashed border-warning/50 bg-muted/25'
                                    : 'border-dashed border-border bg-muted/25'
                                  : isCustom
                                    ? 'border-warning/50 bg-warning/[0.04]'
                                    : 'border-border bg-card',
                              activeDrag?.kind === 'target' && activeDrag.key === target.key && 'opacity-50',
                            ]}>
                            {@render targetControls(target, mark)}
                            <div
                              role="button"
                              tabindex="0"
                              aria-label={m.model_editor_edit_destination_value({ index: targetIndex(target) + 1 })}
                              class="flex min-w-0 grow cursor-grab flex-wrap items-center gap-x-1.5 gap-y-0.5 self-stretch rounded-md py-0.5 pr-1.5 pl-1 select-none active:cursor-grabbing"
                              onpointerdown={(event) => lanes.startTargetPointerDrag(event, target, false)}
                              onclick={() => onEditTarget(target)}
                              onkeydown={(event) => lanes.handleTargetCardKeydown(event, target)}>
                              <span
                                class={[
                                  'mr-auto max-w-full truncate font-medium @lg/targets:max-w-[14rem]',
                                  providerDisabled ? 'text-muted-foreground' : 'text-foreground',
                                ]}>
                                {providerLabel(target)}
                              </span>
                              {@render targetLimits(target)}
                              <span class="sr-only">{modelIdentity.label}</span>
                              {#if isCustom}
                                <Badge size="compact" variant="warning">
                                  {m.model_editor_custom_badge()}
                                  {#if timeoutDiffHint}
                                    <span class="font-technical tabular-nums">{timeoutDiffHint}</span>
                                  {/if}
                                </Badge>
                              {/if}
                              {@render targetIssues(issueLabels)}
                            </div>
                          </div>
                        {/each}
                      </div>
                    {/if}
                  </div>
                {/each}
              </div>
            </section>

            {#if laneIndex < targetLanes.length - 1}
              {@const lowerLane = targetLanes[laneIndex + 1]}
              {@render priorityConnector(
                { position: 'between', upperPriority: lane.priority, lowerPriority: lowerLane.priority },
                `between-${lane.priority}-${lowerLane.priority}`,
                laneIndex + 1,
                laneIndex + 2,
              )}
            {/if}
          {/each}
        </div>
        {@render priorityConnector({ position: 'bottom' }, 'bottom', null, null)}
      {/if}
    </div>

    <TargetDock
      {targets}
      {lanes}
      {runtime}
      {purpose}
      {providers}
      {providerById}
      {workers}
      {providerDescriptorNames}
      {onEditTarget}
      {onRemoveTarget}
      {onOpenGroupConfig} />
  </div>
{/if}
