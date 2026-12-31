<script lang="ts">
import { untrack } from 'svelte'
import * as m from '#lib/paraglide/messages.js'
import { effectiveModelDisplayName, logicalModelSecondaryId, routePurposeLabels } from '#lib/logical-model.js'
import type { SearchComboboxOption } from '#lib/search-combobox-option.js'
import type {
  BindRouteInput,
  ProviderModelOperation,
  ProviderModelSummary,
  Route,
  RoutePurpose,
  VendorCapability,
} from '#lib/types.js'
import OperationSelect from './operation-select.svelte'
import { selectedPurposes } from './operations.js'
import {
  buildProviderBindInput,
  compatibleRoutesForPurpose,
  defaultDestinationForPurpose,
  findExactRouteByModelId,
  initialBindSelection,
  purposeUsedByProviderModel,
  supportedRoutePurposes,
  type BindConfirmation,
  type BindDestinationMode,
  type ResolveModel,
} from './bind-plan.js'

import SearchCombobox from '#lib/components/search-combobox.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open?: boolean
  model: ProviderModelSummary | null
  providerId: string
  resolveModel: ResolveModel
  routes: readonly Route[]
  preferredPurpose?: RoutePurpose
  submitting: boolean
  submitError: string
  onOpenChange: (open: boolean) => void
  channelCapabilities: readonly VendorCapability[]
  savedPurposes?: RoutePurpose[]
  onConfirm: (input: BindRouteInput, meta: BindConfirmation) => void
}

let {
  open = false,
  model,
  providerId,
  resolveModel,
  routes,
  preferredPurpose,
  submitting,
  submitError,
  onOpenChange,
  channelCapabilities,
  savedPurposes,
  onConfirm,
}: Props = $props()

const eligible = $derived(model ? supportedRoutePurposes(model) : [])
const declaring = $derived(eligible.length === 0)
let operations = $state<ProviderModelOperation[]>([])
const purposes = $derived(declaring ? selectedPurposes(operations) : eligible)
const isMultiPurpose = $derived(purposes.length > 1)

const initialSelection = $derived.by(() => {
  if (!open || !model) return null
  const activeModel = { id: model.id, route_purposes: eligible }
  const activeProviderId = providerId
  const activePreferredPurpose = preferredPurpose
  return untrack(() =>
    initialBindSelection(activeModel, routes, activeProviderId, resolveModel, activePreferredPurpose),
  )
})

let selectedPurpose = $derived<RoutePurpose>(initialSelection?.purpose ?? 'inference')
let mode = $derived<BindDestinationMode>(initialSelection?.mode ?? 'create')
let existingRouteId = $derived(initialSelection?.existingRouteId ?? '')
let newRouteId = $derived(initialSelection?.newRouteId ?? '')
let validationError = $derived(initialSelection ? '' : '')

const compatibleRoutes = $derived(
  model ? compatibleRoutesForPurpose(routes, providerId, model.id, selectedPurpose, resolveModel) : [],
)

const existingRouteOptions = $derived<SearchComboboxOption[]>(
  compatibleRoutes.map((route) => ({
    value: route.model_id,
    label: effectiveModelDisplayName(route),
    detail: logicalModelSecondaryId(route),
    keywords: [route.model_id, route.display_name ?? ''],
    technical: !logicalModelSecondaryId(route),
  })),
)

const effectiveMode = $derived<BindDestinationMode>(compatibleRoutes.length > 0 ? mode : 'create')

const modeOptions = $derived([
  { value: 'existing' as const, label: m.provider_model_catalog_confirm_add_mode_existing() },
  { value: 'create' as const, label: m.provider_model_catalog_confirm_add_mode_create() },
])

const takenRouteIds = $derived(new Set(routes.map((route) => route.model_id)))

const trimmedNewRouteId = $derived(newRouteId.trim())
const duplicateNewRouteId = $derived(
  effectiveMode === 'create' && trimmedNewRouteId.length > 0 && takenRouteIds.has(trimmedNewRouteId),
)

const canSubmit = $derived.by(() => {
  if (!model || submitting || !purposes.includes(selectedPurpose)) return false
  if (savedPurposes && !savedPurposes.includes(selectedPurpose)) return false
  if (effectiveMode === 'existing') return existingRouteId.trim().length > 0
  return trimmedNewRouteId.length > 0 && !duplicateNewRouteId
})

function changeOperations(next: ProviderModelOperation[]): void {
  if (submitting || !model) return
  const current = purposes.includes(selectedPurpose)
    ? { purpose: selectedPurpose, mode, existingRouteId, newRouteId }
    : undefined
  operations = next
  const selection = initialBindSelection(
    { id: model.id, route_purposes: purposes },
    routes,
    providerId,
    resolveModel,
    preferredPurpose,
    current,
  )
  if (!selection || selection === current) return
  selectedPurpose = selection.purpose
  mode = selection.mode
  existingRouteId = selection.existingRouteId
  newRouteId = selection.newRouteId
  validationError = ''
}

function selectPurpose(purpose: RoutePurpose): void {
  if (submitting || !model) return
  selectedPurpose = purpose
  const next = defaultDestinationForPurpose(model.id, purpose, routes, providerId, resolveModel)
  mode = next.mode
  existingRouteId = next.existingRouteId
  newRouteId = next.newRouteId
  validationError = ''
}

function handleModeChange(nextMode: BindDestinationMode): void {
  if (submitting) return
  mode = nextMode
  if (nextMode === 'existing' && !existingRouteId && compatibleRoutes[0]) {
    existingRouteId = compatibleRoutes[0].model_id
  }
  validationError = ''
}

function purposeHint(purpose: RoutePurpose): { label: string; variant: 'secondary' | 'outline' } {
  if (!model) return { label: m.provider_model_catalog_confirm_add_purpose_new(), variant: 'outline' }
  if (purposeUsedByProviderModel(routes, providerId, model.id, purpose, resolveModel)) {
    return { label: m.provider_model_catalog_confirm_add_purpose_in_use(), variant: 'secondary' }
  }
  const exact = findExactRouteByModelId(routes, model.id)
  if (exact?.purpose === purpose) {
    return { label: m.provider_model_catalog_confirm_add_purpose_existing(), variant: 'secondary' }
  }
  return { label: m.provider_model_catalog_confirm_add_purpose_new(), variant: 'outline' }
}

function handleSubmit(event: SubmitEvent): void {
  event.preventDefault()
  if (!model || !canSubmit) return
  if (effectiveMode === 'create') {
    if (!trimmedNewRouteId) {
      validationError = m.provider_model_catalog_confirm_add_new_route_id_required()
      return
    }
    if (takenRouteIds.has(trimmedNewRouteId)) {
      validationError = m.provider_model_catalog_confirm_add_new_route_id_exists({ id: trimmedNewRouteId })
      return
    }
  } else if (!existingRouteId.trim()) {
    return
  }
  validationError = ''
  const targetRouteId = effectiveMode === 'existing' ? existingRouteId.trim() : trimmedNewRouteId
  const input = buildProviderBindInput({
    providerId,
    modelId: model.id,
    purpose: selectedPurpose,
    mode: effectiveMode,
    existingRouteId,
    newRouteId: trimmedNewRouteId,
  })
  onConfirm(input, { mode: effectiveMode, routeId: targetRouteId, operations: declaring ? operations : undefined })
}

const displayError = $derived(validationError || submitError)
</script>

<Dialog.Root
  bind:open={
    () => open,
    (next: boolean) => {
      if (!submitting || next) onOpenChange(next)
    }
  }>
  <Dialog.Layout
    class="sm:max-w-lg"
    showCloseButton={!submitting}
    onEscapeKeydown={(event: KeyboardEvent) => submitting && event.preventDefault()}>
    {#snippet header()}
      <Dialog.Title>
        {declaring ? m.provider_declaration_title() : m.provider_model_catalog_confirm_add_title()}
      </Dialog.Title>
      <Dialog.Description>
        {declaring
          ? m.provider_declaration_description()
          : isMultiPurpose
            ? m.provider_model_catalog_confirm_add_multi_purpose_description()
            : m.provider_model_catalog_confirm_add_conflict_description()}
      </Dialog.Description>
    {/snippet}

    {#if model}
      <form id="confirm-add-provider-model-form" class="flex min-w-0 flex-col gap-4" onsubmit={handleSubmit}>
        <div class="flex min-w-0 flex-col gap-0.5 rounded-lg border border-border bg-muted/35 px-3 py-2.5">
          <span class="truncate text-sm font-medium">{model.name}</span>
          <span class="truncate font-technical text-xs text-muted-foreground">{model.id}</span>
        </div>

        {#if declaring && !savedPurposes}
          <OperationSelect
            {channelCapabilities}
            value={operations}
            disabled={submitting}
            presets
            onChange={changeOperations} />
        {/if}
        {#if purposes.length > 0}
          {#if !declaring || isMultiPurpose}
            <Field.Field orientation="vertical">
              <Field.Label id="confirm-add-purpose-label">
                {declaring ? m.provider_declaration_bind_one() : m.route_purpose_label()}
              </Field.Label>
              <div role="radiogroup" aria-labelledby="confirm-add-purpose-label" class="grid gap-2">
                {#each purposes as purpose (purpose)}
                  {@const checked = selectedPurpose === purpose}
                  {@const hint = purposeHint(purpose)}
                  <button
                    type="button"
                    role="radio"
                    aria-checked={checked}
                    disabled={submitting || (savedPurposes && !savedPurposes.includes(purpose))}
                    class={[
                      'flex w-full items-center justify-between gap-3 rounded-lg border px-3 py-2.5 text-left text-sm transition-colors',
                      checked
                        ? 'border-brand bg-accent/60 text-foreground'
                        : 'border-border bg-background text-foreground hover:bg-muted/50',
                      submitting && 'pointer-events-none opacity-60',
                    ]}
                    onclick={() => selectPurpose(purpose)}>
                    <span class="flex min-w-0 items-center gap-2.5">
                      <span
                        aria-hidden="true"
                        class={[
                          'grid size-4 shrink-0 place-items-center rounded-full border',
                          checked ? 'border-brand' : 'border-input',
                        ]}>
                        {#if checked}
                          <span class="size-2 rounded-full bg-brand"></span>
                        {/if}
                      </span>
                      <span class="truncate font-medium">{routePurposeLabels[purpose]()}</span>
                    </span>
                    <Badge variant={hint.variant} class="shrink-0">{hint.label}</Badge>
                  </button>
                {/each}
              </div>
            </Field.Field>
          {/if}
          {#if compatibleRoutes.length > 0}
            <Field.Field orientation="vertical">
              <Field.Label id="confirm-add-destination-label">
                {m.provider_model_catalog_confirm_add_destination_label()}
              </Field.Label>
              <SegmentedControl
                ariaLabelledby="confirm-add-destination-label"
                options={modeOptions}
                value={effectiveMode}
                disabled={submitting}
                onValueChange={handleModeChange} />
            </Field.Field>
          {/if}

          {#if effectiveMode === 'existing'}
            <Field.Field orientation="vertical">
              <Field.Label for="confirm-add-existing-route">
                {m.provider_model_catalog_confirm_add_existing_route_label()}
              </Field.Label>
              <SearchCombobox
                id="confirm-add-existing-route"
                value={existingRouteId}
                options={existingRouteOptions}
                placeholder={m.provider_model_catalog_confirm_add_existing_route_placeholder()}
                emptyText={m.common_no_matching_models()}
                ariaLabel={m.provider_model_catalog_confirm_add_existing_route_label()}
                disabled={submitting}
                onValueChange={(value: string) => {
                  existingRouteId = value
                  validationError = ''
                }} />
            </Field.Field>
          {:else}
            <Field.Field orientation="vertical">
              <Field.Label for="confirm-add-new-route-id">
                {m.provider_model_catalog_confirm_add_new_route_id_label()}
              </Field.Label>
              <Input
                id="confirm-add-new-route-id"
                class="font-technical"
                bind:value={newRouteId}
                disabled={submitting}
                oninput={() => (validationError = '')}
                required />
              {#if duplicateNewRouteId}
                <p class="text-xs text-destructive" role="alert">
                  {m.provider_model_catalog_confirm_add_new_route_id_exists({ id: trimmedNewRouteId })}
                </p>
              {/if}
            </Field.Field>
          {/if}
        {/if}
        {#if displayError && !duplicateNewRouteId}
          <p class="text-sm text-destructive" role="alert">{displayError}</p>
        {/if}
      </form>
    {/if}

    {#snippet footer()}
      <Button variant="outline" onclick={() => onOpenChange(false)} disabled={submitting}>
        {m.common_cancel()}
      </Button>
      <Button type="submit" form="confirm-add-provider-model-form" disabled={!canSubmit} aria-busy={submitting}>
        {#if submitting}<Spinner data-icon="inline-start" />{/if}
        {savedPurposes
          ? m.common_retry()
          : declaring
            ? m.provider_declaration_submit()
            : effectiveMode === 'existing'
              ? m.provider_model_catalog_confirm_add_submit_existing()
              : m.provider_model_catalog_confirm_add_submit_create()}
      </Button>
    {/snippet}
  </Dialog.Layout>
</Dialog.Root>
