<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import {
  canToggleCapability,
  deriveMediaGenerationSectionState,
  localizeMediaGenerationError,
  withCapabilityEnabled,
  withCapabilityRoute,
} from '#lib/media-generation.js'
import { idNameOption } from '#lib/search-combobox-option.js'
import type {
  MediaGenerationCapabilityConfig,
  MediaGenerationConfig,
  MediaGenerationConfigView,
  MediaGenerationKind,
  MediaGenerationValidation,
} from '#lib/types.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import SettingsSheet from '#lib/components/settings/settings-sheet.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  kind: MediaGenerationKind
  capability: MediaGenerationCapabilityConfig
  validation: MediaGenerationValidation
  commit: (buildNext: (current: MediaGenerationConfig) => MediaGenerationConfig) => Promise<MediaGenerationConfigView>
}

let { kind, capability, validation, commit }: Props = $props()

const queryClient = useQueryClient()

const labelTable = {
  image: {
    title: () => m.media_generation_image_title(),
    enable: () => m.media_generation_image_enable(),
    enableHelp: () => m.media_generation_image_enable_help(),
    savingEnabledState: () => m.media_generation_image_saving_enabled_state(),
    routeTitle: () => m.media_generation_image_route_title(),
    routeHint: () => m.media_generation_image_route_hint(),
    clearRoute: () => m.media_generation_image_clear_route(),
    clearRouteTitle: () => m.media_generation_image_clear_route_title(),
    clearRouteImpact: () => m.media_generation_image_clear_route_impact(),
    savingRoute: () => m.media_generation_image_saving_route(),
    noEligibleRoutes: () => m.media_generation_image_no_eligible_routes(),
    routesNotLoaded: () => m.media_generation_image_routes_not_loaded(),
  },
  speech: {
    title: () => m.media_generation_speech_title(),
    enable: () => m.media_generation_speech_enable(),
    enableHelp: () => m.media_generation_speech_enable_help(),
    savingEnabledState: () => m.media_generation_speech_saving_enabled_state(),
    routeTitle: () => m.media_generation_speech_route_title(),
    routeHint: () => m.media_generation_speech_route_hint(),
    clearRoute: () => m.media_generation_speech_clear_route(),
    clearRouteTitle: () => m.media_generation_speech_clear_route_title(),
    clearRouteImpact: () => m.media_generation_speech_clear_route_impact(),
    savingRoute: () => m.media_generation_speech_saving_route(),
    noEligibleRoutes: () => m.media_generation_speech_no_eligible_routes(),
    routesNotLoaded: () => m.media_generation_speech_routes_not_loaded(),
  },
}

const labels = $derived(labelTable[kind])
const routeInputId = $derived(`media-generation-${kind}-route`)

const eligibleRoutesQuery = createQuery(() => ({
  queryKey: ['media-generation-eligible-routes', kind],
  queryFn: () => admin.mediaGeneration.eligibleRoutes(kind),
}))

// 保存中的选择先显示；请求结束后回到服务器确认值（成功即新值，失败即旧值）。
let pendingRoute = $state<string | null | undefined>(undefined)
let routeSaving = $state(false)
let routeError = $state('')
let toggleSaving = $state(false)
let toggleError = $state('')
let clearOpen = $state(false)
let clearSaving = $state(false)
let clearError = $state('')

const eligibleRoutes = $derived(eligibleRoutesQuery.data ?? [])
const savedRouteId = $derived(capability.route_id ?? null)
const routeDraft = $derived(pendingRoute === undefined ? savedRouteId : pendingRoute)
const sectionBusy = $derived(routeSaving || clearSaving || toggleSaving)
const sectionState = $derived(
  deriveMediaGenerationSectionState({
    kind,
    capability,
    validation,
    eligibleRoutesLoaded: eligibleRoutesQuery.isSuccess,
    eligibleRoutesError: eligibleRoutesQuery.isError,
    eligibleRouteCount: eligibleRoutes.length,
    busy: sectionBusy,
  }),
)
const savedRoute = $derived(eligibleRoutes.find((route) => route.id === savedRouteId))
const clearSummary = $derived(savedRouteId ? savedRoute?.name || savedRouteId : m.media_generation_no_route())

async function toggleEnabled(enabled: boolean): Promise<void> {
  if (sectionBusy || !canToggleCapability(capability, validation, enabled)) return

  toggleSaving = true
  toggleError = ''
  try {
    await commit((current) => withCapabilityEnabled(current, kind, enabled))
  } catch (error) {
    toggleError = localizeMediaGenerationError(kind, error)
  } finally {
    toggleSaving = false
  }
}

async function persistRoute(routeId: string): Promise<void> {
  if (sectionBusy) return

  pendingRoute = routeId
  routeSaving = true
  routeError = ''
  try {
    await commit((current) => withCapabilityRoute(current, kind, routeId))
    pendingRoute = undefined
    toggleError = ''
    await queryClient.invalidateQueries({ queryKey: ['models'] })
  } catch (error) {
    // 即时保存失败：选择回到服务器确认值，错误留在当前区段以便重试。
    pendingRoute = undefined
    routeError = localizeMediaGenerationError(kind, error)
  } finally {
    routeSaving = false
  }
}

function chooseRoute(value: string): void {
  if (sectionBusy || !value) return
  if (value === routeDraft && !routeError) return
  void persistRoute(value)
}

function openClear(): void {
  if (sectionBusy || !savedRouteId) return
  clearError = ''
  clearOpen = true
}

async function unlinkRoute(): Promise<void> {
  if (clearSaving || !savedRouteId) return
  clearSaving = true
  clearError = ''
  try {
    // 解除绑定同时关闭当前子能力，显式保存后才生效，不影响另一项媒体生成能力。
    await commit((current) => withCapabilityRoute(current, kind, null))
    pendingRoute = undefined
    routeError = ''
    toggleError = ''
    await queryClient.invalidateQueries({ queryKey: ['models'] })
    clearOpen = false
    toast.success(m.media_generation_settings_saved())
  } catch (error) {
    clearError = localizeMediaGenerationError(kind, error)
  } finally {
    clearSaving = false
  }
}
</script>

<SettingsSection id="media-generation-{kind}" title={labels.title()}>
  <SettingRow
    title={labels.enable()}
    hint={labels.enableHelp()}
    description={sectionState.enableDescription}
    layout="inline">
    {#snippet children({ titleId, descriptionId })}
      {#if toggleSaving}<Spinner aria-label={labels.savingEnabledState()} />{/if}
      <Switch
        bind:checked={() => capability.enabled, (value: boolean) => void toggleEnabled(value)}
        disabled={sectionState.toggleDisabled}
        aria-busy={toggleSaving}
        aria-labelledby={titleId}
        aria-describedby={descriptionId} />
    {/snippet}
  </SettingRow>

  <SettingRow
    title={labels.routeTitle()}
    hint={labels.routeHint()}
    labelFor={routeInputId}
    layout="stacked"
    description={sectionState.showEmptyRoutesDescription ? labels.noEligibleRoutes() : undefined}>
    <div class="flex w-full min-w-0 flex-wrap items-center gap-2 @min-[28rem]/setting-row:flex-nowrap">
      {#if eligibleRoutesQuery.isPending}
        <Skeleton class="h-9 w-full min-w-0 flex-1" aria-label={m.media_generation_routes_loading()} aria-busy="true" />
      {:else}
        <SearchCombobox
          id={routeInputId}
          class="w-full min-w-0 @min-[28rem]/setting-row:w-auto @min-[28rem]/setting-row:flex-1"
          value={routeDraft ?? ''}
          options={eligibleRoutes.map(idNameOption)}
          placeholder={m.media_generation_no_route()}
          emptyText={m.common_no_matching_models()}
          disabled={sectionState.comboboxDisabled}
          onValueChange={chooseRoute} />
        {#if routeSaving}
          <Spinner class="shrink-0" aria-label={labels.savingRoute()} />
        {/if}
        {#if sectionState.showAddModelLink}
          <Button variant="outline" size="sm" class="shrink-0" href="/models/new">
            {m.connect_add_a_model()}
          </Button>
        {/if}
        {#if savedRouteId}
          <Button type="button" variant="outline" size="sm" class="shrink-0" disabled={sectionBusy} onclick={openClear}>
            {labels.clearRoute()}
          </Button>
        {/if}
      {/if}
    </div>
  </SettingRow>

  {#if sectionState.showValidationAlert || toggleError || routeError || eligibleRoutesQuery.isError}
    <div class="flex flex-col gap-3 px-4 pb-3">
      {#if sectionState.showValidationAlert}
        <Alert.Root variant={sectionState.validationAlertVariant} role={capability.enabled ? 'alert' : 'status'}>
          <Alert.Description>{sectionState.validationMessage}</Alert.Description>
        </Alert.Root>
      {/if}
      {#if toggleError}
        <Alert.Root variant="destructive" role="alert">
          <Alert.Description>{toggleError}</Alert.Description>
        </Alert.Root>
      {/if}
      {#if routeError}
        <Alert.Root variant="destructive" role="alert">
          <Alert.Description>{routeError}</Alert.Description>
        </Alert.Root>
      {/if}
      {#if eligibleRoutesQuery.isError}
        <RequestFailure
          title={labels.routesNotLoaded()}
          message={localizeBackendErrorMessage(eligibleRoutesQuery.error)}
          retry={() => eligibleRoutesQuery.refetch()}
          retrying={eligibleRoutesQuery.isFetching} />
      {/if}
    </div>
  {/if}
</SettingsSection>

<SettingsSheet
  bind:open={clearOpen}
  title={labels.clearRouteTitle()}
  submitLabel={m.media_generation_clear_route_submit()}
  footerNote={labels.clearRouteImpact()}
  submitDisabled={savedRouteId === null}
  saving={clearSaving}
  error={clearError}
  draft={() => null}
  onsubmit={unlinkRoute}>
  <SettingRow title={labels.routeTitle()} value={clearSummary} layout="inline" />
</SettingsSheet>
