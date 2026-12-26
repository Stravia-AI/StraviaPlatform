<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import CpuIcon from '@lucide/svelte/icons/cpu'
import GripVerticalIcon from '@lucide/svelte/icons/grip-vertical'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import type { ComponentProps } from 'svelte'
import type { Provider, RoutePurpose, WorkerSummaryView } from '#lib/types.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import type { RouteTargetForm, RouteTargetGroupScope } from '../route-targets-form.js'
import type { createTargetLanes } from './target-lanes.svelte.js'
import type { createTargetRuntime } from './target-runtime.svelte.js'
import TargetStatusMark from './target-status-mark.svelte'
import {
  groupDisplayName,
  groupModelSummary,
  providerTypeLabel,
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
  providerById: ReadonlyMap<string, Provider>
  workers: readonly WorkerSummaryView[]
  providerDescriptorNames: ReadonlyMap<string, string>
  onEditTarget: (target: RouteTargetForm) => void
  onRemoveTarget: (target: RouteTargetForm) => void
  onOpenGroupConfig: (scope: RouteTargetGroupScope, modelId: string, providerType: string) => void
}

let {
  targets,
  lanes,
  runtime,
  purpose,
  providers,
  providerById,
  workers,
  providerDescriptorNames,
  onEditTarget,
  onRemoveTarget,
  onOpenGroupConfig,
}: Props = $props()

const activeDrag = $derived(lanes.activeDrag)
const isDragging = $derived(activeDrag !== null)
const draggedKeys = $derived(lanes.draggedKeys)
const disabledTargets = $derived(lanes.disabledTargets)
const disabledGroups = $derived(lanes.dock.groups)
const disabledDuplicatedModels = $derived(lanes.dock.duplicatedModels)

function targetIndex(target: RouteTargetForm): number {
  return targets.findIndex((candidate) => candidate.key === target.key)
}

function providerLabel(target: RouteTargetForm): string {
  return targetProviderLabel(target, providerById, workers)
}

function typeLabel(providerType: string): string {
  return providerTypeLabel(providerType, providerById, workers, providerDescriptorNames)
}
</script>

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

{#snippet disabledTargetCard(target: RouteTargetForm, disambiguatingTypeLabel = '')}
  {@const isWorker = target.backendKind === 'worker'}
  {@const summary = isWorker ? undefined : selectedSummary(target)}
  {@const issueLabels = targetIssueLabels(target, summary, purpose, providers)}
  {@const modelIdentity = targetModelIdentity(target, summary)}
  {@const { providerDisabled, mark } = runtime.targetPresentation(target)}
  {@const isCustom = target.configMode === 'custom'}
  {@const hasError = mark?.tone === 'error' || issueLabels.length > 0}
  <div class="relative min-w-0">
    <div
      data-slot="target-card"
      data-enabled="false"
      data-backend-kind={target.backendKind}
      data-provider-disabled={providerDisabled ? 'true' : undefined}
      data-key={target.key}
      data-config-mode={target.configMode}
      class={[
        'group flex w-full min-w-0 items-center rounded-md border bg-background pr-10 transition-[border-color,background-color,opacity] hover:border-primary/40 motion-reduce:transition-none',
        hasError
          ? 'border-destructive/50 bg-destructive/[0.04]'
          : providerDisabled
            ? 'border-dashed border-border bg-muted/25'
            : isCustom
              ? 'border-warning/50 bg-warning/[0.04]'
              : 'border-border',
        draggedKeys.has(target.key) && 'opacity-50',
      ]}>
      {@render targetControls(target, mark)}
      <div
        role="button"
        tabindex="0"
        aria-label={m.model_editor_edit_destination_value({ index: targetIndex(target) + 1 })}
        class="flex min-w-0 flex-1 cursor-grab flex-col items-start rounded-md py-2 pr-2.5 pl-1 text-left select-none active:cursor-grabbing"
        onpointerdown={(event) => lanes.startTargetPointerDrag(event, target, false)}
        onclick={() => onEditTarget(target)}
        onkeydown={(event) => lanes.handleTargetCardKeydown(event, target)}>
        <div class="flex w-full min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
          {#if isWorker}
            <Badge size="compact" variant="outline" data-slot="target-worker-badge">
              <CpuIcon class="size-3" aria-hidden="true" />
              {m.model_editor_worker_badge()}
            </Badge>
          {/if}
          <span
            class={[
              'min-w-0 font-medium wrap-anywhere',
              modelIdentity.technical && 'font-technical text-sm',
              providerDisabled && 'text-muted-foreground',
            ]}>
            {modelIdentity.label}
          </span>
          <span class="min-w-0 max-w-full text-sm wrap-anywhere text-muted-foreground">
            {providerLabel(target)}
          </span>
          {#if disambiguatingTypeLabel}
            <Badge size="compact" variant="outline" data-slot="target-provider-type" class="max-w-full truncate">
              {disambiguatingTypeLabel}
            </Badge>
          {/if}
          {#if isCustom}
            <Badge size="compact" variant="warning">
              {m.model_editor_custom_badge()}
            </Badge>
          {/if}
        </div>
        {#if issueLabels.length > 0}
          <div class="mt-1.5 flex w-full min-w-0 flex-wrap gap-1.5">
            {#each issueLabels as label (label)}
              <Badge variant="destructive" class="h-auto max-w-full whitespace-normal">{label}</Badge>
            {/each}
          </div>
        {/if}
      </div>
    </div>
    <Button
      type="button"
      variant="ghost"
      size="icon"
      class="absolute top-1/2 right-0 size-10 -translate-y-1/2 @2xl/targets:size-8"
      aria-label={m.model_editor_remove_destination_value({ index: targetIndex(target) + 1 })}
      onclick={() => onRemoveTarget(target)}>
      <Trash2Icon />
    </Button>
  </div>
{/snippet}

<aside
  data-slot="target-dock"
  class={[
    'min-w-0 rounded-lg border border-dashed p-3 transition-[border-color,background-color] duration-150 motion-reduce:transition-none',
    isDragging
      ? 'border-primary/60 bg-primary/5 data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/15'
      : 'border-border',
  ]}
  aria-label={m.model_editor_disabled_targets()}>
  <div class={['flex items-center justify-between gap-3 px-1', disabledTargets.length > 0 && 'mb-2.5']}>
    <div class="flex min-w-0 items-center gap-2">
      <h3 class="font-medium">{m.model_editor_disabled_targets()}</h3>
      <Field.Help hint={m.model_editor_disabled_targets_help()} />
    </div>
    <Badge variant="secondary" class="tabular-nums">{disabledTargets.length}</Badge>
  </div>
  {#if disabledTargets.length > 0}
    <div class="flex flex-col gap-2">
      {#each disabledGroups as group (group.key)}
        {@const isWorkerGroup = group.targets[0]?.backendKind === 'worker'}
        {@const groupTypeLabel = typeLabel(group.providerType)}
        {@const showDisambiguatingType = Boolean(
          !isWorkerGroup && groupTypeLabel && disabledDuplicatedModels.has(group.model.trim()),
        )}
        {#if !isWorkerGroup && group.targets.length >= 2}
          {@const groupSummary = groupModelSummary(group)}
          {@const groupName = groupDisplayName(group, groupSummary)}
          {@const groupBeingDragged = activeDrag?.kind === 'group' && activeDrag.key === group.key}
          <div
            data-slot="target-model-group"
            data-model={group.model}
            data-provider-type={group.providerType}
            data-pooled="true"
            class={[
              'flex flex-col gap-1.5 rounded-md border border-border/70 bg-muted/20 p-2 transition-opacity',
              groupBeingDragged && 'opacity-50',
            ]}>
            <div class="flex items-center justify-between gap-1 px-0.5 text-muted-foreground">
              <div class="flex min-w-0 flex-1 flex-wrap items-center gap-1.5 text-xs">
                <span
                  data-slot="target-group-drag-handle"
                  role="presentation"
                  title={m.model_editor_group_drag_hint()}
                  class="-my-1 -ml-1.5 flex size-9 shrink-0 cursor-grab touch-none items-center justify-center rounded text-muted-foreground hover:bg-muted hover:text-foreground active:cursor-grabbing @2xl/targets:size-7"
                  onpointerdown={(event) => lanes.startGroupPointerDrag(event, group)}>
                  <GripVerticalIcon class="size-4" aria-hidden="true" />
                </span>
                <span title={groupName} class="truncate font-medium text-muted-foreground">{groupName}</span>
                {#if groupTypeLabel}
                  <Badge size="compact" variant="outline" data-slot="target-provider-type" class="max-w-full truncate">
                    {groupTypeLabel}
                  </Badge>
                {/if}
                <Badge variant="secondary" class="shrink-0 tabular-nums">
                  {m.model_editor_group_accounts_count({ count: group.targets.length })}
                </Badge>
              </div>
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
            </div>
            <div class="flex flex-col gap-1.5">
              {#each group.targets as target (target.key)}
                {@render disabledTargetCard(target)}
              {/each}
            </div>
          </div>
        {:else}
          <div
            data-slot="target-model-group"
            data-model={group.model}
            data-provider-type={group.providerType}
            data-pooled="false"
            class="min-w-0">
            {#each group.targets as target (target.key)}
              {@render disabledTargetCard(target, showDisambiguatingType ? groupTypeLabel : '')}
            {/each}
          </div>
        {/if}
      {/each}
    </div>
  {/if}
</aside>
