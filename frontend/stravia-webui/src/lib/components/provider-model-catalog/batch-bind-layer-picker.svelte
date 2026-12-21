<script lang="ts">
import CheckIcon from '@lucide/svelte/icons/check'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import CpuIcon from '@lucide/svelte/icons/cpu'

import * as m from '#lib/paraglide/messages.js'
import type { Provider, Target } from '#lib/types.js'
import type { BatchBindRow } from './batch-bind-plan.js'

import ProviderMark from '#lib/components/provider-mark.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'

const BASE_COLLISION_PADDING = 12
const FOOTER_CLEARANCE = 4
const NO_HOVER_OR_NARROW_MEDIA = '(hover: none), (max-width: 639px)'

interface Props {
  row: BatchBindRow
  targetName: string
  provider: Provider
  providerById: ReadonlyMap<string, Provider>
  selectedIndex: number
  disabled?: boolean
  portalTarget?: HTMLElement | null
  onSelect: (index: number) => void
}

let {
  row,
  targetName,
  provider,
  providerById,
  selectedIndex,
  disabled = false,
  portalTarget = null,
  onSelect,
}: Props = $props()

let open = $state(false)
let previewIndex = $state(0)
let isNoHoverOrNarrow = $state(false)
let touchInteraction = $state(false)
let collisionPadding = $state<Partial<Record<'top' | 'right' | 'bottom' | 'left', number>>>({
  top: BASE_COLLISION_PADDING,
  right: BASE_COLLISION_PADDING,
  bottom: BASE_COLLISION_PADDING,
  left: BASE_COLLISION_PADDING,
})

const optionRefs: Array<HTMLButtonElement | null> = []

const multiLane = $derived(row.lanes.length > 1)
const currentLayerText = $derived(layerLabel(selectedIndex))
const previewLane = $derived(row.lanes[previewIndex])
const showApplyButton = $derived(isNoHoverOrNarrow || touchInteraction)

function layerLabel(index: number): string {
  return m.model_editor_layer_value({ index: index + 1 })
}

function targetModelLabel(target: Target): string {
  if (target.backend_kind === 'worker') {
    return `${target.engine_id} / ${target.model}`
  }
  return target.model
}

function measureCollisionPadding(): void {
  if (!portalTarget) return
  const viewportW = window.innerWidth
  const viewportH = window.innerHeight
  const dialogRect = portalTarget.getBoundingClientRect()
  const footerRect = portalTarget.querySelector<HTMLElement>('[data-slot="dialog-footer"]')?.getBoundingClientRect()
  const left = Math.max(BASE_COLLISION_PADDING, Math.ceil(dialogRect.left))
  const right = Math.max(BASE_COLLISION_PADDING, Math.ceil(viewportW - dialogRect.right))
  const maxBottom = Math.max(BASE_COLLISION_PADDING, viewportH - BASE_COLLISION_PADDING * 2)
  const bottom = footerRect
    ? Math.max(BASE_COLLISION_PADDING, Math.min(maxBottom, Math.ceil(viewportH - footerRect.top + FOOTER_CLEARANCE)))
    : BASE_COLLISION_PADDING
  collisionPadding = { top: BASE_COLLISION_PADDING, right, bottom, left }
}

function handleOpenChange(next: boolean): void {
  if (next) {
    previewIndex = selectedIndex
    touchInteraction = false
    isNoHoverOrNarrow = window.matchMedia(NO_HOVER_OR_NARROW_MEDIA).matches
    measureCollisionPadding()
  }
  open = next
}

function chooseLane(index: number): void {
  if (disabled) return
  onSelect(index)
  open = false
}

function focusOption(index: number, preventScroll = false): void {
  optionRefs[index]?.focus({ preventScroll })
}

function handleOptionClick(event: MouseEvent, index: number): void {
  if (event.detail > 0 && showApplyButton) {
    focusOption(index, true)
    return
  }
  chooseLane(index)
}

function handleListKeydown(event: KeyboardEvent): void {
  const count = row.lanes.length
  const current = previewIndex
  let next = current
  if (event.key === 'ArrowDown') next = (current + 1) % count
  else if (event.key === 'ArrowUp') next = (current - 1 + count) % count
  else if (event.key === 'Home') next = 0
  else if (event.key === 'End') next = count - 1
  else return
  event.preventDefault()
  focusOption(next)
}

$effect(() => {
  if (!open || !portalTarget) return
  const el = portalTarget
  const query = window.matchMedia(NO_HOVER_OR_NARROW_MEDIA)
  const update = () => {
    isNoHoverOrNarrow = query.matches
    measureCollisionPadding()
  }
  const observer = new ResizeObserver(update)
  observer.observe(el)
  window.addEventListener('resize', update)
  query.addEventListener('change', update)
  el.addEventListener('animationend', update)
  return () => {
    window.removeEventListener('resize', update)
    query.removeEventListener('change', update)
    el.removeEventListener('animationend', update)
    observer.disconnect()
  }
})
</script>

<div class="flex shrink-0 items-center">
  {#if multiLane}
    <Popover.Root open={open && !disabled} onOpenChange={handleOpenChange}>
      <Popover.Trigger {disabled}>
        {#snippet child({ props })}
          <Button
            {...props}
            type="button"
            variant="outline"
            size="xs"
            data-slot="batch-bind-layer-trigger"
            aria-haspopup="dialog"
            aria-label={m.provider_batch_layer_select_aria({
              layer: currentLayerText,
              model: row.model.id,
              route: targetName,
            })}
            {disabled}
            class="font-technical tabular-nums">
            <span>{currentLayerText}</span>
            <ChevronDownIcon data-icon="inline-end" class="text-muted-foreground" />
          </Button>
        {/snippet}
      </Popover.Trigger>

      <Popover.Content
        portalProps={{ to: portalTarget ?? undefined }}
        side="top"
        align="end"
        sideOffset={6}
        {collisionPadding}
        hideWhenDetached
        aria-label={m.provider_batch_layer_picker_aria({ model: row.model.id, route: targetName })}
        class="max-h-[22rem] w-[min(calc(100vw-2rem),27rem)] max-w-(--bits-popover-content-available-width) gap-0 overflow-hidden p-0"
        onOpenAutoFocus={(event: Event) => {
          event.preventDefault()
          focusOption(previewIndex, true)
          optionRefs[previewIndex]?.scrollIntoView({ block: 'nearest' })
        }}>
        <div class="flex min-h-0 max-h-[min(22rem,var(--bits-popover-content-available-height))] flex-col sm:flex-row">
          <div
            role="listbox"
            data-lane-listbox={row.key}
            aria-label={m.provider_batch_layer_list_aria()}
            tabindex={-1}
            onkeydown={handleListKeydown}
            class="flex max-h-32 shrink-0 scroll-py-1.5 flex-col gap-0.5 overflow-y-auto p-1.5 sm:max-h-none sm:w-40">
            {#each row.lanes as lane, index (lane.priority)}
              {@const isSelected = index === selectedIndex}
              {@const isHighlighted = index === previewIndex}
              <button
                bind:this={optionRefs[index]}
                type="button"
                role="option"
                data-lane-option={index}
                aria-selected={isSelected}
                tabindex={isHighlighted ? 0 : -1}
                data-highlighted={isHighlighted ? '' : undefined}
                class={[
                  'flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-xs transition-colors duration-[140ms] outline-none focus-visible:ring-2 focus-visible:ring-ring/60 motion-reduce:transition-none',
                  isHighlighted ? 'bg-accent text-accent-foreground' : 'text-foreground hover:bg-muted/60',
                ]}
                onpointermove={(event) => {
                  // 键盘重开时，静止指针下新出现的选项不应抢走焦点。
                  if (event.pointerType === 'mouse' && !isNoHoverOrNarrow && !isHighlighted) focusOption(index, true)
                }}
                onpointerdown={(event) => {
                  touchInteraction = event.pointerType === 'touch'
                }}
                onfocus={() => {
                  previewIndex = index
                }}
                onclick={(event: MouseEvent) => handleOptionClick(event, index)}>
                <span class="flex min-w-0 flex-col">
                  <span class="font-medium tabular-nums">{layerLabel(index)}</span>
                  <span
                    class={[
                      'text-[0.6875rem] tabular-nums',
                      isHighlighted ? 'text-accent-foreground/80' : 'text-muted-foreground',
                    ]}>
                    {m.provider_batch_layer_target_count({ count: lane.targets.length })}
                  </span>
                </span>
                {#if isSelected}
                  <CheckIcon class="size-3.5 shrink-0 text-primary" aria-hidden="true" />
                {/if}
              </button>
            {/each}
          </div>

          {#if previewLane}
            <div
              data-slot="batch-bind-layer-preview"
              aria-live="polite"
              class="flex min-h-0 min-w-0 flex-1 flex-col border-t border-border bg-muted/35 sm:border-t-0 sm:border-l">
              <div class="flex min-h-0 flex-1 flex-col gap-2.5 overflow-y-auto p-3">
                <div class="flex items-center justify-between gap-2">
                  <span
                    class={[
                      'inline-flex shrink-0 items-center rounded-md px-2 py-0.5 font-technical text-xs font-medium whitespace-nowrap tabular-nums',
                      previewIndex === 0
                        ? 'bg-primary text-primary-foreground'
                        : 'border border-border bg-background text-foreground',
                    ]}>
                    {layerLabel(previewIndex)}
                  </span>
                  <span class="truncate text-xs text-muted-foreground">
                    {m.provider_batch_preview_joining()}
                  </span>
                </div>

                <div class="flex flex-col gap-1.5">
                  <p class="text-xs font-medium text-muted-foreground">
                    {m.provider_batch_preview_existing_targets()}
                  </p>
                  <ul class="flex flex-col gap-1">
                    {#each previewLane.targets as target (target.id)}
                      {@const matchedProvider =
                        target.backend_kind === 'provider' ? providerById.get(target.provider_id) : undefined}
                      {@const label =
                        target.backend_kind === 'provider'
                          ? (matchedProvider?.name ?? target.provider_id)
                          : target.worker_id}
                      <li class="flex items-center gap-2 rounded-md bg-background/85 px-2 py-1.5 ring-1 ring-border/70">
                        {#if target.backend_kind === 'provider'}
                          <ProviderMark
                            class="size-5 shrink-0 text-[0.625rem]"
                            name={label}
                            icon={matchedProvider?.vendor ?? matchedProvider?.protocol}
                            logo={matchedProvider?.id} />
                        {:else}
                          <span
                            class="grid size-5 shrink-0 place-items-center rounded-md border border-border bg-muted/60 text-muted-foreground"
                            aria-hidden="true">
                            <CpuIcon class="size-3" />
                          </span>
                        {/if}
                        <div class="min-w-0 flex-1">
                          <div class="flex items-center gap-1.5">
                            <span class="truncate text-xs font-medium text-foreground">
                              {label}
                            </span>
                          </div>
                          <div class="truncate font-technical text-[0.6875rem] text-muted-foreground">
                            {targetModelLabel(target)}
                          </div>
                        </div>
                      </li>
                    {/each}
                  </ul>
                </div>

                <div class="flex flex-col gap-1.5">
                  <p class="text-xs font-medium text-muted-foreground">
                    {m.provider_batch_preview_incoming()}
                  </p>
                  <div
                    class="flex items-center gap-2 rounded-md border border-dashed border-primary/50 bg-primary/[0.06] px-2 py-1.5">
                    <ProviderMark
                      class="size-5 shrink-0 text-[0.625rem]"
                      name={provider.name}
                      icon={provider.vendor ?? provider.protocol}
                      logo={provider.id} />
                    <div class="min-w-0 flex-1">
                      <div class="flex items-center gap-1.5">
                        <span class="truncate text-xs font-medium text-foreground">
                          {provider.name}
                        </span>
                        <Badge variant="default" size="xs" class="shrink-0">
                          {m.provider_batch_preview_incoming_badge()}
                        </Badge>
                      </div>
                      <div class="truncate font-technical text-[0.6875rem] text-muted-foreground">
                        {row.model.id}
                      </div>
                    </div>
                  </div>
                </div>
              </div>

              {#if showApplyButton}
                <div class="shrink-0 border-t border-border/70 bg-background/80 p-2">
                  <Button
                    type="button"
                    size="sm"
                    class="h-8 w-full text-xs"
                    data-slot="batch-bind-layer-apply"
                    onclick={() => chooseLane(previewIndex)}>
                    {m.provider_batch_layer_use({ layer: layerLabel(previewIndex) })}
                  </Button>
                </div>
              {/if}
            </div>
          {/if}
        </div>
      </Popover.Content>
    </Popover.Root>
  {:else}
    <span
      data-slot="batch-bind-layer-label"
      class="inline-flex h-6 shrink-0 items-center rounded-md border border-border bg-muted/40 px-2 font-technical text-xs text-muted-foreground tabular-nums">
      {currentLayerText}
    </span>
  {/if}
</div>
