import * as m from '#lib/paraglide/messages.js'
import { SvelteSet } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import { startDragAutoscroll } from '#lib/drag-autoscroll.js'
import { beginPointerDrag } from '#lib/pointer-drag.js'
import type { Provider } from '#lib/types.js'
import {
  isTargetConfigured,
  groupLaneTargetsByModel,
  type RouteTargetGroupScope,
  mergeLaneIntoUpper,
  moveModelGroupToDock,
  moveModelGroupToInsertion,
  moveModelGroupToLane,
  moveRouteTargetToDock,
  moveRouteTargetToInsertion,
  moveTargetToLaneWithInheritance,
  priorityLanes,
  reorderRouteTargetBefore,
  stepModelGroup,
  stepTargetSplitMerge,
  swapAdjacentLanes,
  type RouteTargetForm,
  type RouteTargetInsertion,
  type RouteTargetModelGroup,
} from '../route-targets-form.js'

type ActiveDrag = { kind: 'target'; key: string } | { kind: 'group'; key: string; keys: string[] } | null
const DROP_ZONE_SELECTOR = [
  '[data-slot="target-priority-connector"]',
  '[data-slot="target-card"][data-enabled="true"]',
  '[data-slot="target-lane"]',
  '[data-slot="target-dock"]',
].join(', ')

interface Options {
  targets: RouteTargetForm[]
  providers: () => Provider[]
  editTarget: (target: RouteTargetForm) => void
  targetProviderLabel: (target: RouteTargetForm) => string
  blockEnableForUnwritableThinking: (target: RouteTargetForm) => Promise<boolean>
}

/** Keep keyboard steps, pointer moves and group actions on the same live lane projection. */
export function createTargetLanes({
  targets,
  providers,
  editTarget,
  targetProviderLabel,
  blockEnableForUnwritableThinking,
}: Options) {
  const targetLanes = $derived(priorityLanes(targets))
  function groupLane(members: RouteTargetForm[], scope: RouteTargetGroupScope) {
    const groups = groupLaneTargetsByModel(members, scope, providers())
    const seen = new SvelteSet<string>()
    const duplicatedModels = new SvelteSet<string>()
    for (const group of groups) {
      if (!group.model) continue
      if (seen.has(group.model)) duplicatedModels.add(group.model)
      else seen.add(group.model)
    }
    return { groups, duplicatedModels }
  }
  const disabledTargets = $derived(targets.filter((target) => !target.enabled))
  const dock = $derived(groupLane(disabledTargets, { enabled: false }))
  let activeDrag = $state<ActiveDrag>(null)
  const isDragging = $derived(activeDrag !== null)
  const draggedKeys = $derived.by(() => {
    if (!activeDrag) return new SvelteSet<string>()
    return activeDrag.kind === 'target' ? new SvelteSet([activeDrag.key]) : new SvelteSet(activeDrag.keys)
  })
  $effect(() => {
    if (isDragging) return startDragAutoscroll()
  })
  async function dropSingleTarget(key: string, zone: Element): Promise<void> {
    const slot = zone.getAttribute('data-slot')
    if (!slot) return
    if (slot === 'target-dock') {
      if (!moveRouteTargetToDock(targets, key)) {
        toast.error(m.model_editor_last_enabled_target_required())
      }
      return
    }

    const target = targets.find((candidate) => candidate.key === key)
    if (!target) return

    if (slot === 'target-priority-connector') {
      if (!isTargetConfigured(target)) {
        toast.error(m.model_editor_complete_target_before_enabling())
        return
      }
      if (!target.enabled && (await blockEnableForUnwritableThinking(target))) return
      const insertion = insertionFromZone(zone)
      if (!insertion) return
      if (!moveRouteTargetToInsertion(targets, key, insertion)) {
        toast.error(m.model_editor_cannot_create_priority_layer())
      }
      return
    }

    const priority = Number(zone.closest('[data-slot="target-lane"]')?.getAttribute('data-priority'))
    if (!Number.isFinite(priority)) return
    const beforeKey = slot === 'target-card' ? (zone.getAttribute('data-key') ?? undefined) : undefined

    if (beforeKey && target.enabled && target.priority === priority) {
      reorderRouteTargetBefore(targets, key, beforeKey)
      return
    }
    if (!target.enabled && (await blockEnableForUnwritableThinking(target))) return
    const moved = moveTargetToLaneWithInheritance(targets, key, priority, providers())
    if (!moved.ok) {
      toast.error(m.model_editor_complete_target_before_enabling())
      return
    }
    if (moved.inheritedFromGroup) {
      toast.info(m.model_editor_group_inherited_toast({ provider: targetProviderLabel(target) }))
    }
  }

  async function dropModelGroup(keys: readonly string[], zone: Element): Promise<void> {
    const slot = zone.getAttribute('data-slot')
    if (!slot) return
    if (slot === 'target-dock') {
      if (!moveModelGroupToDock(targets, keys)) {
        toast.error(m.model_editor_last_enabled_target_required())
      }
      return
    }

    const members = targets.filter((candidate) => keys.includes(candidate.key))
    if (members.length === 0) return
    if (members.some((member) => !isTargetConfigured(member))) {
      toast.error(m.model_editor_complete_target_before_enabling())
      return
    }
    for (const member of members) {
      if (!member.enabled && (await blockEnableForUnwritableThinking(member))) return
    }

    if (slot === 'target-priority-connector') {
      const insertion = insertionFromZone(zone)
      if (!insertion) return
      if (!moveModelGroupToInsertion(targets, keys, insertion)) {
        toast.error(m.model_editor_cannot_create_priority_layer())
      }
      return
    }

    const priority = Number(zone.closest('[data-slot="target-lane"]')?.getAttribute('data-priority'))
    if (!Number.isFinite(priority)) return
    moveGroup(keys, priority)
  }

  function moveGroup(keys: readonly string[], priority: number) {
    const moved = moveModelGroupToLane(targets, keys, priority, providers())
    if (!moved.ok) {
      toast.error(m.model_editor_complete_target_before_enabling())
      return
    }
    if (moved.syncedShared > 0) {
      toast.info(m.model_editor_group_synced_toast({ count: moved.syncedShared }))
    }
  }

  function insertionFromZone(zone: Element): RouteTargetInsertion | null {
    const position = zone.getAttribute('data-position') ?? ''
    if (position === 'top' || position === 'empty') return { position: 'top' }
    if (position === 'bottom') return { position: 'bottom' }
    const upperPriority = Number(zone.getAttribute('data-upper-priority'))
    const lowerPriority = Number(zone.getAttribute('data-lower-priority'))
    if (!Number.isFinite(upperPriority) || !Number.isFinite(lowerPriority)) return null
    return { position: 'between', upperPriority, lowerPriority }
  }

  function startTargetPointerDrag(event: PointerEvent, target: RouteTargetForm, fromHandle: boolean): void {
    if (!fromHandle) {
      if (event.pointerType === 'touch') return
      if ((event.target as Element | null)?.closest('button, a, input, select')) return
    } else {
      event.stopPropagation()
    }
    startPointerDrag(event, { kind: 'target', key: target.key })
  }

  function startGroupPointerDrag(event: PointerEvent, group: RouteTargetModelGroup): void {
    event.stopPropagation()
    startPointerDrag(event, { kind: 'group', key: group.key, keys: group.targets.map((member) => member.key) })
  }

  function startPointerDrag(event: PointerEvent, drag: NonNullable<ActiveDrag>) {
    const selector = drag.kind === 'target' ? '[data-slot="target-card"]' : '[data-slot="target-model-group"]'
    const source = (event.currentTarget as HTMLElement).closest<HTMLElement>(selector)
    if (!source) return
    beginPointerDrag(event, {
      source,
      zoneSelector: DROP_ZONE_SELECTOR,
      onStart: () => {
        activeDrag = drag
      },
      onDrop: async (zone) => {
        try {
          if (!zone) return
          if (drag.kind === 'target') await dropSingleTarget(drag.key, zone)
          else await dropModelGroup(drag.keys, zone)
        } finally {
          activeDrag = null
        }
      },
      onCancel: () => {
        activeDrag = null
      },
    })
  }

  function handleStepSingleTarget(target: RouteTargetForm, direction: 'up' | 'down'): void {
    const result = stepTargetSplitMerge(targets, target.key, direction, providers())
    if (result.ok && result.inheritedFromGroup) {
      toast.info(m.model_editor_group_inherited_toast({ provider: targetProviderLabel(target) }))
    }
  }

  function handleTargetCardKeydown(event: KeyboardEvent, target: RouteTargetForm): void {
    if (event.target !== event.currentTarget) return
    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault()
      editTarget(target)
      return
    }
    if (
      !event.ctrlKey &&
      !event.metaKey &&
      !event.shiftKey &&
      (event.key === 'ArrowUp' || event.key === 'ArrowDown') &&
      target.enabled
    ) {
      event.preventDefault()
      handleStepSingleTarget(target, event.key === 'ArrowUp' ? 'up' : 'down')
    }
  }

  // ==================== Layer & Group Quick Actions ====================

  function handleSwapLanes(upperPriority: number, lowerPriority: number): void {
    swapAdjacentLanes(targets, upperPriority, lowerPriority)
  }

  function handleMergeLaneIntoUpper(lowerPriority: number, upperPriority: number): void {
    const result = mergeLaneIntoUpper(targets, lowerPriority, upperPriority, providers())
    if (result.syncedShared > 0) {
      toast.info(m.model_editor_group_synced_toast({ count: result.syncedShared }))
    }
  }

  function handleStepGroup(group: RouteTargetModelGroup, direction: 'up' | 'down'): void {
    stepModelGroup(
      targets,
      group.targets.map((member) => member.key),
      direction,
    )
  }

  function handleMoveGroupToExistingLayer(group: RouteTargetModelGroup, targetPriority: number): void {
    moveGroup(
      group.targets.map((member) => member.key),
      targetPriority,
    )
  }

  function handleSplitGroupToNewLayer(group: RouteTargetModelGroup, laneIndex: number): void {
    const keys = group.targets.map((member) => member.key)
    const currentLane = targetLanes[laneIndex]
    if (!currentLane) return
    const insertion: RouteTargetInsertion =
      laneIndex < targetLanes.length - 1
        ? {
            position: 'between',
            upperPriority: currentLane.priority,
            lowerPriority: targetLanes[laneIndex + 1].priority,
          }
        : { position: 'bottom' }
    if (!moveModelGroupToInsertion(targets, keys, insertion)) {
      toast.error(m.model_editor_cannot_create_priority_layer())
    }
  }

  function handleDisableGroup(group: RouteTargetModelGroup): void {
    if (
      !moveModelGroupToDock(
        targets,
        group.targets.map((member) => member.key),
      )
    ) {
      toast.error(m.model_editor_last_enabled_target_required())
    }
  }
  return {
    groupLane,
    get dock() {
      return dock
    },
    get disabledTargets() {
      return disabledTargets
    },
    get activeDrag() {
      return activeDrag
    },
    get targetLanes() {
      return targetLanes
    },
    get draggedKeys() {
      return draggedKeys
    },
    startTargetPointerDrag,
    startGroupPointerDrag,
    handleStepSingleTarget,
    handleTargetCardKeydown,
    handleSwapLanes,
    handleMergeLaneIntoUpper,
    handleStepGroup,
    handleMoveGroupToExistingLayer,
    handleSplitGroupToNewLayer,
    handleDisableGroup,
  }
}
