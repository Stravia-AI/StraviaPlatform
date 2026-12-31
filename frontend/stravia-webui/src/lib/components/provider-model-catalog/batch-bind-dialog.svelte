<script lang="ts">
import AlertCircleIcon from '@lucide/svelte/icons/circle-alert'
import ArrowRightIcon from '@lucide/svelte/icons/arrow-right'
import LayersIcon from '@lucide/svelte/icons/layers'
import { SvelteMap, SvelteSet } from 'svelte/reactivity'

import { onDestroy, tick } from 'svelte'
import { toast } from 'svelte-sonner'
import { batchBindErrorIndex, localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, logicalModelSecondaryId, routePurposeLabels } from '#lib/logical-model.js'
import * as m from '#lib/paraglide/messages.js'
import type { BindRouteInput, Provider } from '#lib/types.js'
import { batchBindInput, type BatchBindRow } from './batch-bind-plan.js'
import BatchBindLayerPicker from './batch-bind-layer-picker.svelte'

import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  skippedModels: number
  rows: BatchBindRow[]
  provider: Provider
  providers: Provider[]
  onClose: () => void
  onSubmit: (inputs: BindRouteInput[]) => Promise<void>
}

let { skippedModels, rows, provider, providers, onClose, onSubmit }: Props = $props()
const errorId = $props.id()
let disposed = false
onDestroy(() => {
  disposed = true
})

const selectedKeys = new SvelteSet<string>()
const selectedLaneIndexes = new SvelteMap<string, number>()
let submitting = $state(false)
let submitError = $state('')
let rowError = $state.raw<{ key: string; message: string } | null>(null)
let dialogRef = $state<HTMLElement | null>(null)

const providerById = $derived(new Map(providers.map((item) => [item.id, item])))
const selectedRows = $derived(rows.filter((row) => selectedKeys.has(row.key)))
const selectedCount = $derived(selectedRows.length)
const allSelected = $derived(rows.length > 0 && selectedCount === rows.length)
const sameProviderRows = $derived(rows.filter((row) => row.sameProvider))

function toggleRow(key: string, checked: boolean): void {
  if (submitting) return
  if (checked) selectedKeys.add(key)
  else selectedKeys.delete(key)
}

function selectAll(): void {
  if (submitting) return
  for (const row of rows) selectedKeys.add(row.key)
}

function invertSelection(): void {
  if (submitting) return
  for (const row of rows) {
    if (selectedKeys.has(row.key)) selectedKeys.delete(row.key)
    else selectedKeys.add(row.key)
  }
}

function selectSameProviderOnly(): void {
  if (submitting) return
  selectedKeys.clear()
  for (const row of sameProviderRows) selectedKeys.add(row.key)
}

function laneIndexFor(row: BatchBindRow): number {
  return selectedLaneIndexes.get(row.key) ?? row.defaultLaneIndex
}

function chooseLane(rowKey: string, index: number): void {
  if (submitting) return
  selectedLaneIndexes.set(rowKey, index)
}

async function handleSubmit(): Promise<void> {
  if (submitting) return
  const batch = selectedRows
  if (batch.length === 0) return

  submitting = true
  submitError = ''
  rowError = null
  try {
    await onSubmit(batch.map((row) => batchBindInput(row, row.lanes[laneIndexFor(row)]?.priority)))
    if (!disposed) onClose()
  } catch (error) {
    const message = localizeBackendErrorMessage(error) || m.provider_batch_submit_failed()
    if (disposed) {
      toast.error(message)
      return
    }
    const index = batchBindErrorIndex(error)
    const row = index === null ? undefined : batch[index]
    if (row) {
      rowError = { key: row.key, message }
      submitError = m.provider_batch_rejected({ model: row.model.id, route: row.routeId })
    } else {
      submitError = message
    }
  } finally {
    if (!disposed) submitting = false
  }
  if (!disposed && submitError) {
    await tick()
    dialogRef
      ?.querySelector<HTMLElement>(rowError ? '[data-error="true"] [role="checkbox"]' : '[role="alert"]')
      ?.focus()
  }
}
</script>

<Dialog.Root
  open={true}
  onOpenChange={(next: boolean) => {
    if (!next && !submitting) onClose()
  }}>
  <Dialog.Layout
    bind:ref={dialogRef}
    class="sm:max-w-3xl"
    showCloseButton={!submitting}
    onEscapeKeydown={(event: KeyboardEvent) => {
      if (submitting) event.preventDefault()
    }}
    onInteractOutside={(event: Event) => {
      if (submitting) event.preventDefault()
    }}>
    {#snippet header()}
      <Dialog.Title>{m.provider_batch_title()}</Dialog.Title>
      <Dialog.Description>
        {m.provider_batch_description({ provider: provider.name })}
        {#if skippedModels}{m.provider_batch_skipped({ count: skippedModels })}{/if}
      </Dialog.Description>
    {/snippet}

    {#if submitError}
      <div
        role="alert"
        tabindex="-1"
        class="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive">
        <AlertCircleIcon class="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
        <span class="min-w-0 flex-1 wrap-anywhere">{submitError}</span>
      </div>
    {/if}

    {#if rows.length === 0}
      <Empty.Root class="border">
        <Empty.Header>
          <Empty.Media variant="icon">
            <LayersIcon />
          </Empty.Media>
          <Empty.Title>{m.provider_batch_empty_title()}</Empty.Title>
          <Empty.Description>
            {m.provider_batch_empty_description({ provider: provider.name })}
          </Empty.Description>
        </Empty.Header>
      </Empty.Root>
    {:else}
      <div class="flex flex-wrap items-center justify-between gap-2">
        <span class="text-xs font-medium text-muted-foreground tabular-nums" data-slot="batch-bind-selected-count">
          {m.provider_batch_selected_count({ selected: selectedCount, total: rows.length })}
        </span>
        <div class="flex flex-wrap items-center gap-1.5">
          <Button type="button" variant="outline" size="xs" disabled={submitting || allSelected} onclick={selectAll}>
            {m.provider_batch_select_all()}
          </Button>
          <Button type="button" variant="outline" size="xs" disabled={submitting} onclick={invertSelection}>
            {m.provider_batch_invert_selection()}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="xs"
            disabled={submitting || sameProviderRows.length === 0}
            onclick={selectSameProviderOnly}>
            {m.provider_batch_select_same_provider()}
          </Button>
        </div>
      </div>

      <div class="shrink-0 divide-y divide-border overflow-hidden rounded-lg border border-border bg-card">
        {#each rows as row (row.key)}
          {@const checked = selectedKeys.has(row.key)}
          {@const error = rowError?.key === row.key ? rowError.message : ''}
          {@const targetName = row.route ? effectiveModelDisplayName(row.route) : row.routeId}
          {@const secondaryId = row.route && logicalModelSecondaryId(row.route)}
          {@const purposeText = routePurposeLabels[row.purpose]()}
          {@const laneIdx = laneIndexFor(row)}

          <div
            data-slot="batch-bind-row"
            data-selected={checked ? 'true' : 'false'}
            data-error={error ? 'true' : 'false'}
            class={[
              'flex flex-col gap-2 px-3 py-2.5 transition-colors duration-[140ms]',
              error ? 'bg-destructive/[0.04]' : checked ? 'bg-accent/35' : 'hover:bg-muted/40',
            ]}>
            <div class="flex items-start justify-between gap-3">
              <label
                class={[
                  'flex min-w-0 flex-1 items-start gap-2.5 select-none',
                  submitting ? 'cursor-not-allowed opacity-70' : 'cursor-pointer',
                ]}>
                <Checkbox
                  class="mt-0.5"
                  {checked}
                  disabled={submitting}
                  aria-label={`${row.model.id} → ${targetName} (${purposeText})`}
                  aria-invalid={error ? 'true' : undefined}
                  aria-describedby={error ? errorId : undefined}
                  onCheckedChange={(value: boolean) => toggleRow(row.key, value)} />
                <span class="flex min-w-0 flex-1 flex-col gap-1">
                  <span class="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-1">
                    <span class="font-technical text-sm font-medium text-foreground wrap-anywhere">
                      {row.model.id}
                    </span>
                    <ArrowRightIcon class="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
                    <span
                      class={['text-sm wrap-anywhere', !row.route || !secondaryId ? 'font-technical' : 'font-medium']}>
                      {targetName}
                    </span>
                    {#if secondaryId}
                      <span class="font-technical text-xs text-muted-foreground wrap-anywhere">
                        {secondaryId}
                      </span>
                    {/if}
                  </span>

                  <span class="flex flex-wrap items-center gap-1.5">
                    <Badge variant="secondary" size="compact">{purposeText}</Badge>
                    {#if !row.route}
                      <Badge variant="outline" size="compact">{m.provider_batch_new_route()}</Badge>
                    {/if}
                    {#if row.sameProvider}
                      <Badge variant="outline" size="compact">{m.provider_batch_same_provider_badge()}</Badge>
                    {/if}
                  </span>
                </span>
              </label>

              <BatchBindLayerPicker
                {row}
                {targetName}
                {provider}
                {providerById}
                selectedIndex={laneIdx}
                disabled={submitting}
                portalTarget={dialogRef}
                onSelect={(index: number) => chooseLane(row.key, index)} />
            </div>

            {#if error}
              <p id={errorId} class="flex items-start gap-1.5 pl-6 text-xs text-destructive">
                <AlertCircleIcon class="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
                <span class="min-w-0 flex-1 wrap-anywhere">{error}</span>
              </p>
            {/if}
          </div>
        {/each}
      </div>
    {/if}

    {#snippet footer()}
      <Button type="button" variant="outline" disabled={submitting} onclick={onClose}>
        {m.common_cancel()}
      </Button>
      <Button
        type="button"
        disabled={submitting || selectedCount === 0}
        aria-busy={submitting}
        onclick={() => void handleSubmit()}>
        {#if submitting}
          <Spinner data-icon="inline-start" />
          {m.provider_batch_submitting()}
        {:else if selectedCount === 0}
          {m.provider_batch_submit_empty()}
        {:else if submitError}
          {m.provider_batch_retry({ count: selectedCount })}
        {:else}
          {m.provider_batch_submit({ count: selectedCount })}
        {/if}
      </Button>
    {/snippet}
  </Dialog.Layout>
</Dialog.Root>
