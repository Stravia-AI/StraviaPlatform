<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import {
  canToggleCapability,
  deriveMediaGenerationSectionState,
  localizeMediaGenerationError,
  withCapabilityEnabled,
} from '#lib/media-generation.js'
import type {
  MediaGenerationCapabilityConfig,
  MediaGenerationConfig,
  MediaGenerationConfigView,
  MediaGenerationKind,
  MediaGenerationValidation,
} from '#lib/types.js'
import MediaGenerationModelList from '#lib/components/media-generation-model-list.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  kind: MediaGenerationKind
  locked: boolean
  capability: MediaGenerationCapabilityConfig
  validation: MediaGenerationValidation
  commit: (buildNext: (current: MediaGenerationConfig) => MediaGenerationConfig) => Promise<MediaGenerationConfigView>
}

let { kind, capability, validation, commit, locked }: Props = $props()

const labelTable = {
  image: {
    title: () => m.media_generation_image_title(),
    enable: () => m.media_generation_image_enable(),
    enableHelp: () => m.media_generation_image_enable_help(),
    savingEnabledState: () => m.media_generation_image_saving_enabled_state(),
    routeTitle: () => m.media_generation_image_route_title(),
    routeHint: () => m.media_generation_image_route_hint(),
    noEligible: () => m.media_generation_image_no_eligible_routes(),
  },
  speech: {
    title: () => m.media_generation_speech_title(),
    enable: () => m.media_generation_speech_enable(),
    enableHelp: () => m.media_generation_speech_enable_help(),
    savingEnabledState: () => m.media_generation_speech_saving_enabled_state(),
    routeTitle: () => m.media_generation_speech_route_title(),
    routeHint: () => m.media_generation_speech_route_hint(),
    noEligible: () => m.media_generation_speech_no_eligible_routes(),
  },
}

const labels = $derived(labelTable[kind])
const eligibleRoutesErrorId = $props.id()
const eligibleRoutesQuery = createQuery(() => ({
  queryKey: ['media-generation-eligible-routes', kind],
  queryFn: () => admin.mediaGeneration.eligibleRoutes(kind),
}))
let toggleSaving = $state(false)
let toggleError = $state('')
const eligibleRoutes = $derived(eligibleRoutesQuery.data ?? [])
const routesEmpty = $derived(eligibleRoutesQuery.isSuccess && eligibleRoutes.length === 0)
const sectionState = $derived(
  deriveMediaGenerationSectionState({
    kind,
    capability,
    validation,
    eligibleRoutesLoaded: eligibleRoutesQuery.isSuccess,
    eligibleRoutesError: eligibleRoutesQuery.isError,
    eligibleRouteCount: eligibleRoutes.length,
    busy: toggleSaving || locked,
  }),
)

async function toggleEnabled(enabled: boolean): Promise<void> {
  if (sectionState.toggleDisabled || !canToggleCapability(capability, validation, enabled)) return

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
</script>

<SettingsSection id="media-generation-{kind}" title={labels.title()}>
  <SettingRow
    title={labels.enable()}
    hint={labels.enableHelp()}
    description={eligibleRoutesQuery.isError ? undefined : sectionState.enableDescription}
    layout="inline">
    {#snippet children({ titleId, descriptionId })}
      {#if toggleSaving}<Spinner aria-label={labels.savingEnabledState()} />{/if}
      <Switch
        bind:checked={() => capability.enabled, (value: boolean) => void toggleEnabled(value)}
        disabled={sectionState.toggleDisabled}
        aria-busy={toggleSaving}
        aria-labelledby={titleId}
        aria-describedby={eligibleRoutesQuery.isError ? eligibleRoutesErrorId : descriptionId} />
    {/snippet}
  </SettingRow>

  {#if routesEmpty}
    <!-- 已启用但没有模型时，区段底部的校验警示已说明原因，这里只保留补齐入口。 -->
    <SettingRow
      title={labels.routeTitle()}
      hint={labels.routeHint()}
      description={capability.enabled ? undefined : labels.noEligible()}>
      <Button variant="outline" size="sm" href={resolve('admin/models/new')}>{m.connect_add_a_model()}</Button>
    </SettingRow>
  {:else}
    <SettingRow title={labels.routeTitle()} hint={labels.routeHint()} layout="stacked">
      <MediaGenerationModelList
        {kind}
        routes={eligibleRoutes}
        loading={eligibleRoutesQuery.isPending}
        error={eligibleRoutesQuery.error}
        errorId={eligibleRoutesErrorId}
        retry={() => eligibleRoutesQuery.refetch()}
        retrying={eligibleRoutesQuery.isFetching} />
    </SettingRow>
  {/if}

  {#if sectionState.showValidationAlert || toggleError}
    <div class="flex flex-col gap-3 px-4 pb-3">
      {#if sectionState.showValidationAlert}
        <Alert.Root variant="destructive" role="alert">
          <Alert.Description>{sectionState.validationMessage}</Alert.Description>
        </Alert.Root>
      {/if}
      {#if toggleError}
        <Alert.Root variant="destructive" role="alert">
          <Alert.Description>{toggleError}</Alert.Description>
        </Alert.Root>
      {/if}
    </div>
  {/if}
</SettingsSection>
