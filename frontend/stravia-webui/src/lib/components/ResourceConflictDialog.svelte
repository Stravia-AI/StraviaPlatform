<script lang="ts" module>
import type { ResourceBlocker } from '#lib/types/worker.js'

export interface ResourceConflictDialogProps {
  open?: boolean
  title?: string
  description?: string
  blockers: readonly ResourceBlocker[]
  onOpenChange?: (open: boolean) => void
  onRetry?: () => void | Promise<void>
  retrying?: boolean
  retryLabel?: string
  /** Optional destructive force override action (e.g., force drain & uninstall component). */
  onForce?: () => void | Promise<void>
  forcing?: boolean
  forceLabel?: string
}
</script>

<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import RotateCwIcon from '@lucide/svelte/icons/rotate-cw'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import {
  blockerDisplayId,
  blockerHref,
  blockerKindLabel,
  groupBlockersByKind,
} from '#lib/resource-conflict.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let {
  open = $bindable(false),
  title,
  description,
  blockers,
  onOpenChange,
  onRetry,
  retrying = false,
  retryLabel,
  onForce,
  forcing = false,
  forceLabel,
}: ResourceConflictDialogProps = $props()

const busy = $derived(retrying || forcing)

const resolvedTitle = $derived(title?.trim() || m.resource_conflict_title())
const resolvedDescription = $derived(description?.trim() || m.resource_conflict_description())
const resolvedRetryLabel = $derived(retryLabel?.trim() || m.resource_conflict_retry())
const groups = $derived(groupBlockersByKind(blockers))

function handleOpenChange(nextOpen: boolean): void {
  open = nextOpen
  onOpenChange?.(nextOpen)
}

function handleNavigate(): void {
  handleOpenChange(false)
}
</script>

<AlertDialog.Root {open} onOpenChange={handleOpenChange}>
  <AlertDialog.Content
    data-slot="resource-conflict-dialog"
    class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg">
    <AlertDialog.Header class="place-items-start! text-left!">
      <div class="flex w-full items-start gap-2.5">
        <span
          class="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-warning/12 text-warning"
          aria-hidden="true">
          <TriangleAlertIcon class="size-4" />
        </span>
        <div class="min-w-0 flex-1 space-y-1">
          <div class="flex flex-wrap items-center gap-2">
            <AlertDialog.Title class="font-structural text-base leading-snug font-semibold">
              {resolvedTitle}
            </AlertDialog.Title>
            {#if blockers.length > 0}
              <Badge variant="secondary" class="font-technical tabular-nums">
                {m.resource_conflict_blocker_count({ count: blockers.length })}
              </Badge>
            {/if}
          </div>
          <AlertDialog.Description class="text-pretty">
            {resolvedDescription}
          </AlertDialog.Description>
        </div>
      </div>
    </AlertDialog.Header>

    {#if groups.length > 0}
      <div
        data-slot="resource-conflict-blockers"
        class="flex max-h-[50svh] flex-col gap-3 overflow-y-auto pr-0.5">
        {#each groups as group (group.kind)}
          <div class="overflow-hidden rounded-lg border border-border bg-card" data-blocker-kind={group.kind}>
            <div class="flex items-center justify-between gap-2 border-b border-border bg-muted/35 px-3 py-1.5">
              <Badge variant="secondary" class="text-[11px] font-medium">
                {blockerKindLabel(group.kind)}
              </Badge>
              <span class="font-technical text-xs text-muted-foreground tabular-nums">{group.items.length}</span>
            </div>
            <ul class="divide-y divide-border">
              {#each group.items as blocker (`${blocker.kind}:${blocker.id}:${blocker.label}`)}
                {@const href = blockerHref(blocker)}
                {@const distinctId = blockerDisplayId(blocker)}
                <li
                  data-slot="resource-conflict-blocker"
                  class="flex items-start justify-between gap-3 px-3 py-2.5">
                  <div class="min-w-0 flex-1 space-y-0.5">
                    <p class="text-sm font-medium text-foreground wrap-anywhere">{blocker.label}</p>
                    {#if distinctId || blocker.detail}
                      <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-muted-foreground">
                        {#if distinctId}
                          <span class="font-technical wrap-anywhere">{distinctId}</span>
                        {/if}
                        {#if distinctId && blocker.detail}
                          <span aria-hidden="true">·</span>
                        {/if}
                        {#if blocker.detail}
                          <span class="wrap-anywhere">{blocker.detail}</span>
                        {/if}
                      </div>
                    {/if}
                  </div>
                  {#if href}
                    <Button
                      {href}
                      variant="outline"
                      size="xs"
                      class="shrink-0"
                      onclick={handleNavigate}>
                      {m.resource_conflict_open_blocker()}
                      <ArrowUpRightIcon data-icon="inline-end" />
                    </Button>
                  {/if}
                </li>
              {/each}
            </ul>
          </div>
        {/each}
      </div>
    {/if}

    <AlertDialog.Footer class="flex-row! flex-wrap justify-end gap-2">
      {#if onForce && forceLabel}
        <Button type="button" variant="destructive" disabled={busy} onclick={() => void onForce()}>
          {#if forcing}
            <Spinner data-icon="inline-start" />
          {/if}
          {forceLabel}
        </Button>
      {/if}
      {#if onRetry}
        <Button type="button" variant="outline" disabled={busy} onclick={() => void onRetry()}>
          {#if retrying}
            <Spinner data-icon="inline-start" />
          {:else}
            <RotateCwIcon data-icon="inline-start" />
          {/if}
          {resolvedRetryLabel}
        </Button>
      {/if}
      <AlertDialog.Cancel disabled={busy}>{m.common_close()}</AlertDialog.Cancel>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
